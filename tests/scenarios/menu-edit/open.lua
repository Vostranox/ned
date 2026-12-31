-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An open menu reflects edits and scheme changes even while a submenu is visible.

local t = ned.test
t.scheme "ned-adv360"
local keys = t.lua "return ned.dirs.config" .. "/keys/"
local function write(name, text)
  t.lua(([[ ned.spawn(function() ned.fs.write(%q, %q, { create_parents = true }) end) ]]):format(keys .. name .. ".lua", text))
  t.settle()
end
local function use(name)
  t.scheme(name)
  t.settle()
  t.eq(t.lua [[ return require("ned.layouts").active() ]], name, t.buffer "Messages")
end
local ok, err = t.config [[
  for _, name in ipairs { "one", "two", "three", "four", "five", "six", "seven", "eight" } do
    ned.command.define("test." .. name, { doc = "Run " .. name .. ".", run = function() ran = name end })
  end
  ned.menus.edit("test.parent", { ["test.one"] = { text = "Earlier" } })
  ned.menu.define {
    name = "test.parent", title = "Parent",
    groups = {
      { title = "Run", { "a", "Alpha", command = "test.one" }, { "b", "Beta", command = "test.two" } },
      { title = "More", { "c", "Child menu", menu = "test.child" } },
    },
  }
  ned.menu.define {
    name = "test.child", title = "Child",
    groups = { { title = "Child", { "k", "Kid", command = "test.three" } } },
  }
]]
t.ok(ok, err)
local function card()
  return t.buffer "menu" or "<no menu>"
end
local function lines(text)
  local n = 0
  for _ in text:gmatch "\n" do
    n = n + 1
  end
  return n
end
local function open()
  t.lua [[ ned.menu.open("test.parent") ]]
  t.settle()
end

local added = {}
for i, name in ipairs { "four", "five", "six", "seven", "eight" } do
  added[#added + 1] = ('["test.%s"] = { key = "%d", text = "Added %s entry", group = "Extra" }'):format(name, i, name)
end
for _, size in ipairs { { 40, 40 }, { 160, 40 } } do
  t.resize(size[1], size[2])
  open()
  local before = card()
  t.ok(before:find("a  Earlier", 1, true), before)
  t.lua("ned.menus.edit('test.parent', { " .. table.concat(added, ", ") .. " })")
  t.settle()
  local after = card()
  t.ok(after:find("5  Added eight entry", 1, true) and after:find("Extra", 1, true), after)
  for line in after:gmatch "[^\n]+" do
    t.ok(#line <= size[1], ("a line wider than the %d-column frame: %s"):format(size[1], line))
  end
  if size[1] == 40 then
    t.ok(lines(after) > lines(before) + 5, "a narrow card grows by a row per entry\n" .. after)
  else
    t.ok(after:find("Run.*Extra") or after:find("Extra.*Run"), after)
    t.ok(lines(after) < lines(before) + 5, "a wide card sets the new group beside the others\n" .. after)
  end
  t.keys "2"
  t.eq(t.lua "return ran", "five")
  t.lua("ned.menus.edit('test.parent', { " .. table.concat(added, ", "):gsub('%b{}', 'false') .. " })")
end

t.resize(100, 30)
open()
t.lua [[ ran = nil; ned.menus.edit("test.parent", { ["test.two"] = false, ["test.one"] = { text = "First" } }) ]]
t.settle()
t.ok(card():find("a  First", 1, true) and not card():find("Beta", 1, true), card())
t.keys "b"
t.eq(t.lua "return ran", nil)
t.keys "C-g C-g"

write("renamed", [[
return { inherits = "ned-adv360", menus = { ["test.parent"] = { entries = { ["test.one"] = { key = "z", text = "Zed" } } } } }
]])
open()
use "renamed"
t.ok(card():find("z  First", 1, true), card())
t.keys "z"
t.eq(t.lua "return ran", "one")
open()
use "ned-adv360"
t.ok(card():find("a  First", 1, true) and not card():find("z  ", 1, true), card())
t.keys "C-g"

open()
t.lua [[ ned.menu.define { name = "test.parent", title = "Parent", groups = { { title = "Run",
  { "a", "Alpha", command = "test.one" }, { "n", "New", command = "test.three" } } } } ]]
t.settle()
t.ok(card():find("n  New", 1, true) and not card():find("Child menu", 1, true), card())
t.keys "n"
t.eq(t.lua "return ran", "three")

t.lua [[ ned.menu.define { name = "test.parent", title = "Parent", groups = {
  { title = "Run", { "a", "Alpha", command = "test.one" }, { "b", "Beta", command = "test.two" } },
  { title = "More", { "c", "Child menu", menu = "test.child" } } } } ]]
open()
t.keys "c"
t.ok(card():find("k  Kid", 1, true), card())
t.lua [[ ran = nil; ned.menus.edit("test.parent", { ["test.two"] = false, ["test.seven"] = { key = "s", text = "Seventh", group = "Run" } }) ]]
t.settle()
t.ok(card():find("k  Kid", 1, true), "the submenu stays on top\n" .. card())
t.lua [[ ned.menu.close() ]]
t.settle()
t.ok(card():find("s  Seventh", 1, true) and not card():find("Beta", 1, true), card())
t.keys "b"
t.eq(t.lua "return ran", nil)
open()
t.keys "s"
t.eq(t.lua "return ran", "seven")
