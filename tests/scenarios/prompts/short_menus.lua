-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
local function rows()
  t.settle()
  return t.lua "return ned.picker.session().inline"
end

t.file(t.lua "return ned.dirs.config" .. "/macros.lua", 'ned.macro.define("keep", "C-a")\n')

-- A configured program puts codex first even on a machine without agent CLIs.
t.lua [[
  ned.opt.agents.default = "codex"
  ned.opt.agents.program = "echo"
  ned.opt.agents.use_acp = {}
  ned.opt.prompt.layout = "inline"

  function choose_colour(closed)
    colour = nil
    ned.spawn(function()
      colour = ned.picker.open {
        prompt = "Colour: ", require_match = closed, default = closed and "blue" or nil, sort = "store",
        source = ned.source.static { name = "colours", category = "paint", key = "c", items = { "red", "blue" } },
      }
    end)
  end
]]
for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.lua [[ ned.opt.prompt.inline_reveal = "typing" ]]
  t.keys "M-x"
  t.eq(rows(), nil, scheme .. " waits for a command name")
  t.keys "agents.new_here RET"
  t.ok((rows() or ""):find("codex", 1, true), t.screen())
  t.keys "C-g"

  t.keys "M-x agents.install_adapter RET"
  local choices = rows() or ""
  t.ok(choices:find("codex") and choices:find("claude"), t.screen())
  t.eq(t.lua "return ned.picker.session().current", nil, scheme)
  t.keys "<down>"
  t.settle()
  t.eq(t.lua "return ned.picker.session().current", choices:match("%S+"), scheme .. " selects the first adapter")
  t.keys "C-g"

  t.keys "M-x macro.delete RET"
  t.eq(rows(), "keep", scheme)
  t.keys "RET"
  t.settle()
  t.ok(t.lua "return ned.picker.session() ~= nil", scheme .. " still requires a macro name")
  t.keys "C-g"

  t.lua "choose_colour(true)"
  t.eq(rows(), "blue   red")
  t.eq(t.lua "return ned.picker.session().current", nil, scheme)
  t.keys "RET"
  t.settle()
  t.eq(t.lua "return colour", "blue", scheme .. " accepts the explicit default")

  t.lua [[
    ned.spawn(function()
      local items = {}
      for i = 1, ned.opt.prompt.max_rows + 1 do items[i] = "item" .. i end
      ned.prompt.choose { prompt = "Item: ", items = items }
    end)
  ]]
  t.eq(rows(), nil, scheme .. " waits on a long list")
  t.keys "C-g"

  t.lua "choose_colour(false)"
  t.eq(rows(), nil, scheme .. " waits when other answers are allowed")
  t.type "red"
  t.eq(rows(), "red")
  t.keys "C-g"

  t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
  t.lua "choose_colour(true)"
  t.eq(rows(), "blue   red")
  t.eq(t.lua "return ned.picker.session().current", "blue", scheme .. " preselects with always")
  t.keys "<down> RET"
  t.settle()
  t.eq(t.lua "return colour", "red", scheme)
end
