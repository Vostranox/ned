-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Exported help results keep their documentation and can be visited and refreshed.

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 40)
t.file(".project", "")
t.open(t.file("notes.txt", "notes\n"))
t.lua [[
  ned.opt.prompt.layout = "list"
  ned.command.define("zqx.split_below", {
    doc = "Split the window into two, the new one below.\n\nMore of it.", run = function() end })
  ned.command.define("zqx.a_much_longer_command_name", { doc = "Do the thing.", run = function() end })
  ned.keymap.set("global", "<f9>", "zqx.split_below")
  ned.option.define { name = "zqx.osc52", type = ned.t.string, default = "allow",
    doc = "What OSC 52 escape sequences the terminal answers.\n\nMore." }
]]

local list = "results: zqx."
local function current()
  return t.lua "return ned.buffer.current().name"
end
local function page()
  return ((t.buffer "Help" or ""):match "^[^\n]*")
end
local function select_list()
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
  ]]):format(list))
end
local function rows()
  local names = {}
  for line in (t.buffer(list) or ""):gmatch "[^\n]+" do
    names[#names + 1] = line
  end
  table.remove(names, 1)
  return names
end
local function export(keys)
  t.keys(keys)
  t.settle()
  t.type "zqx."
  t.settle()
  t.keys "M-a"
  t.settle()
end

export "M-x"
t.eq(current(), list, "the export shows, selected")
t.ok(t.buffer(list):find('^Run command "zqx%." in .-   2 items\n'), "the header: " .. t.buffer(list))
local names = rows()
t.eq(#names, 2)
local screen = t.screen()
t.ok(screen:find("zqx.split_below  Split the window into two, the new one below.", 1, true),
  "its documentation after the name: " .. screen)
t.ok(screen:find("Split the window into two, the new one below%.%s+<f9>"), "its key at the right edge")
t.ok(screen:find("zqx.a_much_longer_command_name  Do the thing.", 1, true), screen)

local function shows(name)
  return page():find("^" .. name:gsub("%.", "%%.") .. " is ") ~= nil
end
t.keys ","
t.settle()
t.eq(current(), list, "the focus stays in the list")
t.ok(shows(names[2]) and page():find(" is a Lua command", 1, true), page())
t.keys "."
t.settle()
t.ok(shows(names[1]), page())
t.eq(current(), list)

t.keys "RET"
t.settle()
t.eq(current(), "Help", "the page selected")

t.lua [[ned.command.define("zqx.third", { doc = "A third one.", run = function() end })]]
select_list()
t.keys "g"
t.settle()
t.ok(t.buffer(list):find("   3 items\n", 1, true), t.buffer(list))
t.ok(t.screen():find("zqx.third  A third one.", 1, true), t.screen())

export "<f1> v"
t.ok(t.buffer(list):find('^Describe option "zqx%." in '), t.buffer(list))
t.eq(table.concat(rows(), " "), "zqx.osc52")
t.ok(t.screen():find("zqx.osc52  What OSC 52 escape sequences the terminal answers.", 1, true), t.screen())
t.keys "<backspace>"
t.settle()
t.eq(current(), list)
t.ok(page():find("^zqx%.osc52 is an option"), page())

export "<f1> C-h"
t.ok(t.buffer(list):find('^help "zqx%." in '), t.buffer(list))
t.ok(t.screen():find("zqx.split_below  Split the window into two, the new one below.", 1, true), t.screen())
local before = rows()
t.keys ","
t.settle()
t.eq(current(), list)
t.ok(shows(before[2]), page())
t.keys "g"
t.settle()
t.eq(table.concat(rows(), " "), table.concat(before, " "), "g runs the search again on its index")
