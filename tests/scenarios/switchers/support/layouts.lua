-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test

-- Accepting the default must visit the same item even when the list grows upward.
local function check(command, prepare, landed)
  for _, layout in ipairs { "float", "list", "bottom_up", "inline" } do
    local bottom = layout == "bottom_up"
    local rendered = bottom and "list" or layout
    t.lua(([[
      ned.opt.prompt.layout = "inline"
      ned.opt.prompt.command_layouts = { [%q] = %q }
      ned.opt.prompt.list_position = %q
      ned.opt.prompt.list_order = %q
    ]]):format(command, rendered, bottom and "above" or "below", bottom and "bottom_up" or "top_down"))
    local expected = prepare()
    local previous = t.lua("return ned.opt.prompt.preselect")
    t.lua [[ ned.opt.prompt.preselect = "prompt" ]]
    t.lua(('ned.spawn(function() ned.command.run(%q) end)'):format(command))
    t.settle()
    t.eq(t.lua("return ned.picker.session().layout"), rendered)
    t.eq(t.lua("return ned.picker.session().current"), expected, command .. " selected")
    t.keys "RET"
    t.settle()
    t.lua(("ned.opt.prompt.preselect = %q"):format(previous))
    landed(expected)
  end
end

local function abbreviated(path)
  local home = os.getenv("HOME") or (t.windows and os.getenv("USERPROFILE"))
  if home then
    if t.windows then home = home:gsub("\\", "/") end
    home = home:gsub("/+$", "")
    if home ~= "" and path:sub(1, #home + 1) == home .. "/" then
      return "~" .. path:sub(#home + 1)
    end
  end
  return path
end

-- The shared buffer is visible only in main. Visiting it must stay in work.
local function check_shared(command, name)
  t.eq(t.lua("return ned.buffer.current().name"), name)
  t.lua(([[ ned.opt.space.buffers = "own"
    ned.space.switch("work")
    ned.space.add_buffer(ned.buffer.get(%q), "work")
    ned.spawn(function() ned.command.run(%q) end)
  ]]):format(name, command))
  t.settle()
  t.eq(t.lua("return ned.picker.session().current"), name)
  t.keys "RET"
  t.settle()
  t.eq(t.lua("return ned.space.current().name"), "work")
  t.eq(t.lua("return ned.buffer.current().name"), name)
end

return check, abbreviated, check_shared
