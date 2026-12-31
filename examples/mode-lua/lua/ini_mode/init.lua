-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Load from init.lua. Trust the grammar source to build it.
--   ned.pkg.add { "ini-mode", dir = "~/src/ned/examples/mode-lua" }

local M = {}

-- Buffer offsets start at zero.
local function sections(buf)
  local starts = {}
  local text = buf:text()
  local at = 1
  while at <= #text do
    local line_end = text:find("\n", at, true) or (#text + 1)
    if text:sub(at, line_end - 1):match("^%s*%[") then
      starts[#starts + 1] = at - 1
    end
    at = line_end + 1
  end
  return starts
end

local function to_section(cx, step)
  local view = cx.view
  local point
  for _, selection in ipairs(view:selections()) do
    if selection.primary then
      point = selection.head
      break
    end
  end
  local starts = sections(cx.buffer)
  local first, last, by = 1, #starts, 1
  if step < 0 then
    first, last, by = #starts, 1, -1
  end
  for i = first, last, by do
    local at = starts[i]
    if (step > 0 and at > point) or (step < 0 and at < point) then
      view:set_selections({ at })
      return
    end
  end
  ned.user_error(step > 0 and "No section after point" or "No section before point")
end

function M.setup()
  ned.command.define("ini.next_section", {
    doc = "Moves point to the next section header of an INI file.",
    run = function(cx) to_section(cx, 1) end,
  })
  ned.command.define("ini.previous_section", {
    doc = "Moves point to the previous section header of an INI file.",
    run = function(cx) to_section(cx, -1) end,
  })
  ned.command.define("ini.sections", {
    doc = "Says how many sections the INI file has.",
    run = function(cx) ned.message("%d sections", #sections(cx.buffer)) end,
  })

  ned.keymap.set_many("ini", {
    ["C-S-<next>"]  = ned.cmd.ini.next_section,
    ["C-S-<prior>"] = ned.cmd.ini.previous_section,
    ["S-<f9>"]      = ned.cmd.ini.sections,
  })

  ned.face.define("markup.heading.ini", { weight = "bold", fg = "#7fbbb3" })
end

return M
