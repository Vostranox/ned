-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Follow the direct parent buttons from directory actions to file actions to general actions.
local t = ned.test
t.area_keys()

local function follow(parent)
  local page = t.buffer "Help" or ""
  t.ok(page:find("Also uses the keys of `" .. parent .. "`.", 1, true), page)
  t.lua([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == "Help" then
        w:select()
        local at = select(2, w.buffer:text():find("Also uses the keys of ", 1, true)) + 1
        w:set_selections({ at })
      end
    end
  ]])
  t.keys "RET"
  t.settle()
  local opened = t.buffer "Help" or ""
  t.ok(opened:find("The keymap " .. parent .. ":", 1, true), opened)
  return opened
end

t.keys "M-x help.describe_keymap RET"
t.type "actions:dir"
t.settle()
t.keys "RET"
t.settle()
local directory = t.buffer "Help" or ""
local doc = "The actions on a directory act.at_point acts on: a file's and the searches in it."
t.ok(directory:find(doc, 1, true), directory)
t.eq(select(2, directory:gsub("\n  RET +", "")), 0, "inherited bindings stay on the parent page")
t.ok(directory:find("\n  C f +act%.find_here "), directory)
local file = follow "actions:file"
t.eq(select(2, file:gsub("\n  RET +file%.find ", "")), 1, "the file map owns RET")
local general = follow "actions"
t.ok(not general:find("Also uses the keys of", 1, true), general)
