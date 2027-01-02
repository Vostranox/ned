-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Help search finds guides by title and opens matching settings and examples in context.

local t = ned.test
t.resize(180, 60)

local function card()
  return t.buffer "picker" or ""
end

local function help()
  return t.buffer "Help" or ""
end

local function from_point()
  return t.lua [[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == "Help" then
        local text = w.buffer:text(0, w.buffer:len())
        local at = w:selections()[1].head
        local start = text:sub(1, at):match ".*\n()" or 1
        return text:sub(start, start + 200)
      end
    end
  ]]
end

t.keys "C-h v"
t.type "prompt.layout"
t.keys "RET"
t.settle()
t.keys "C-h C-h"
t.settle()
local start = card()
t.ok(start:find("Recent", 1, true) and start:find(" option +prompt%.layout"), "the page seen lately:\n" .. start)
t.ok(not start:find("What's new", 1, true) and not start:find(" news "), "no news:\n" .. start)
t.ok(start:find("Guides", 1, true), "the guides' title:\n" .. start)
t.keys "C-g"

t.keys "C-h i"
t.settle()
t.ok(card():find(" guide +Help"), "the first guide first:\n" .. card())
t.ok(card():find(" guide +Keys"), card())
t.keys "C-g"

t.keys "C-h C-h"
t.type "The leader and key hints"
t.settle()
t.keys "RET"
t.settle()
t.ok(help():find("# The leader and key hints", 1, true), help())

for _, case in ipairs {
  { "trusted_dirs", "Project settings" },
  { "init_options", "Project settings" },
  { "bg-green", "Themes" },
  { "syntax-function-call", "Themes" },
  { "distant_fg", "Themes" },
} do
  local key, title = case[1], case[2]
  t.keys "C-h i"
  t.type(key)
  t.settle()
  t.ok(card():find(" guide +" .. title), key .. ":\n" .. card())
  t.keys "C-g"
end

t.keys "C-h C-h"
t.type "markers that make"
t.settle()
t.ok(card():find(" example +init%.lua: the markers"), card())
t.keys "RET"
t.settle()
t.ok(help():find("# Project settings", 1, true), "its guide:\n" .. help())
t.ok(from_point():find("root_markers", 1, true), "at its code: " .. from_point())

t.lua [[ ned.spawn(function() ned.command.run("help.show", { "guide", "help" }) end) ]]
t.settle()
t.ok(help():find("# Help", 1, true), help())
t.ok(not help():lower():find("manual", 1, true), "no guide says manual")

-- The guide describes a picker action even when no picker is open.
t.ok(help():find("`E`", 1, true), help())
t.lua [[
  ned.keymap.set("actions", "E", false)
  ned.keymap.set("actions", "<f9>", { cmd = ned.cmd.prompt.export, when = "prompt.picking" })
]]
t.keys "q"
t.lua [[ ned.spawn(function() ned.command.run("help.show", { "guide", "help" }) end) ]]
t.settle()
t.ok(help():find("`<f9>`", 1, true) and not help():find("`E`", 1, true), help())
