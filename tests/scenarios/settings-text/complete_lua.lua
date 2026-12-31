-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The settings provider completes Lua option names and values without a language server.

local t = ned.test
t.area_keys()
local ok, err = t.config [[ ned.keymap.set("global", "C-f", "complete.at_point") ]]
t.ok(ok, err)

local config = t.lua "return ned.dirs.config"
local file = config .. "/init.lua"
local f = assert(io.open(file, "wb"))
f:write "-- mine\n"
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
    local line = b:pos({ line = 2 })
    b:delete(line, b:len())
    b:insert(line, %q)
    ned.view.current():set_selections({ b:len() })
  ]]):format(text))
  t.keys "C-f"
  t.settle()
  return popup()
end

local groups = complete "ned.opt.pro"
t.ok(groups:find("prompt", 1, true), "the groups:\n" .. groups)
t.keys "C-g"
local keys = complete "ned.opt.prompt.lay"
t.ok(keys:find("layout", 1, true), "the keys of prompt:\n" .. keys)
t.keys "C-g"
local values = complete 'ned.opt.prompt.layout = "'
for _, value in ipairs { 'inline', 'list', 'float' } do
  t.ok(values:find(value, 1, true), value .. " is a value of prompt.layout:\n" .. values)
end
t.keys "C-g"
local names = complete 'ned.option.set("completion.au'
t.ok(names:find("completion.auto", 1, true), "the full names:\n" .. names)
t.keys "TAB"
t.settle()
t.ok(t.buffer("init.lua"):find('ned.option.set("completion.auto', 1, true), t.buffer("init.lua"))

t.lua [[
  ned.opt.completion.auto = "inline_unique"
  local b = ned.buffer.current()
  local start = b:pos({ line = 2 })
  b:delete(start, b:len())
  local prefix = 'ned.opt.completion.auto = "'
  b:insert(start, prefix .. '" -- keep')
  ned.view.current():set_selections({ start + #prefix })
]]
t.type "inline_u"
t.settle()
t.keys "TAB"
t.settle()
t.eq(t.buffer("init.lua"), '-- mine\nned.opt.completion.auto = "inline_unique" -- keep')
