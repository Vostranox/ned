-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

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

local function complete(text, after)
  after = after or ""
  t.lua(([[
    local b = ned.buffer.current()
    local line = b:pos({ line = 2 })
    b:delete(line, b:len())
    b:insert(line, %q)
    ned.view.current():set_selections({ b:len() - %d })
  ]]):format(text .. after, #after))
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
for _, fn in ipairs { "info", "watch" } do
  local options = complete("ned.option." .. fn .. "('completion.au")
  t.ok(options:find("completion.auto", 1, true), fn .. " takes an option name:\n" .. options)
  t.keys "C-g"
end

for _, fn in ipairs { "append", "remove" } do
  local lists = complete("ned.opt." .. fn .. "('agents.")
  t.ok(lists:find("agents.use_acp", 1, true), fn .. " takes a list name:\n" .. lists)
  t.ok(not lists:find("agents.program", 1, true), "only lists:\n" .. lists)
  t.keys "C-g"
end

local names = complete 'ned.option.set("completion.au'
t.ok(names:find("completion.auto", 1, true), "the full names:\n" .. names)
t.keys "TAB"
t.settle()
t.ok(t.buffer("init.lua"):find('ned.option.set("completion.auto', 1, true), t.buffer("init.lua"))

complete([[ned.option.set("ui.line_numbers", 'abso]], [[te', { mode = "markdown" })]])
t.keys "TAB"
t.settle()
t.eq(t.buffer("init.lua"), [[-- mine
ned.option.set("ui.line_numbers", 'absolute', { mode = "markdown" })]])

complete([[ned.option.set('frame.decorations', fal]], ")")
t.keys "TAB"
t.settle()
t.eq(t.buffer("init.lua"), "-- mine\nned.option.set('frame.decorations', false)")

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

-- A matching prefix in another option group is a different completion.
for _, filtered in ipairs { false, true } do
  t.lua [[
    local b = ned.buffer.current()
    local a, other = "ned.opt.prompt.lay", "ned.opt.completion.lay"
    b:delete(0, b:len())
    b:insert(0, a .. "\n" .. other .. "\n" .. a)
    ned.view.current():set_selections({ #a, #a + 1 + #other, b:len() }, { primary = 3 })
  ]]
  t.keys "C-f"
  t.settle()
  if filtered then
    t.keys "M-SPC"
    t.type "out"
    t.settle()
  end
  t.keys "TAB"
  t.settle()
  t.eq(t.buffer("init.lua"), "ned.opt.prompt.layout\nned.opt.completion.lay\nned.opt.prompt.layout")
end

-- Keep the remaining key or string at each cursor exactly once.
t.lua [[
  local b = ned.buffer.current()
  local a, other = "ned.opt.prompt.layout\n", "ned.opt.prompt.label\n"
  b:delete(0, b:len())
  b:insert(0, a .. other .. "ned.opt.prompt.laut")
  ned.view.current():set_selections({ #a - #"out\n", #a + #other - #"abel\n", b:len() - #"ut" }, { primary = 3 })
]]
t.keys "C-f"
t.settle()
t.keys "TAB"
t.settle()
t.eq(t.buffer("init.lua"), "ned.opt.prompt.layout\nned.opt.prompt.label\nned.opt.prompt.layout")

t.lua [[
  local b = ned.buffer.current()
  local prefix = 'ned.opt.completion.auto = "inline_u'
  local a = prefix .. 'nique" -- keep\n'
  b:delete(0, b:len())
  b:insert(0, a .. prefix .. 'e"')
  ned.view.current():set_selections({ #prefix, #a + #prefix }, { primary = 1 })
]]
t.keys "C-f"
t.settle()
t.keys "TAB"
t.settle()
t.type "!"
t.eq(t.buffer("init.lua"), 'ned.opt.completion.auto = "inline_unique!" -- keep\nned.opt.completion.auto = "inline_unique!"')
