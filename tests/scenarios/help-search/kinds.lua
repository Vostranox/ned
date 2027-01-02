-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Help search counts matches by kind and ranks exact names first.

local t = ned.test
t.area_keys()
t.resize(180, 44)

local function card()
  return t.buffer "picker" or ""
end

local function count(name)
  local n = card():match(" " .. name .. " (%d+) ")
  return n and tonumber(n)
end

local function row(tag, name)
  for line in card():gmatch "[^\n]+" do
    local at = line:find(" " .. tag .. " ", 1, true)
    if at and line:find(name, 1, true) then
      return line
    end
  end
end

local function finds(input, tag, name)
  t.keys "C-h C-h"
  t.type(input)
  t.settle()
  t.ok(row(tag, name), ("%q finds the %s %s:\n%s"):format(input, tag, name, card()))
  t.keys "C-g"
end

t.keys "C-h C-h"
t.settle()
t.eq(t.lua "local s = ned.picker.session() return s and s.layout", "float", "the search shows in the card")
local all = count "All"
t.ok(all and all > 2000, "All counts every entry: " .. tostring(all))
local kinds = { "Commands", "Options", "Keys", "Faces", "Modes", "Lua", "Guides", "Examples", "Keymaps" }
for _, chip in ipairs(kinds) do
  t.ok((count(chip) or 0) > 0, chip .. " has entries:\n" .. card())
end
t.ok(card():match(" Keymaps %d+ \n"), "the last chip ends the row:\n" .. card())
t.keys "M-x"
t.type "picker.chip_next"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "picker.chip_next")
local command_rows = t.screen()
t.ok(command_rows:match("picker%.chip_next[^\n]*TAB"), "the parent prompt binds the command:\n" .. command_rows)
t.keys "C-g"
t.keys "M-x"
t.type "picker.chip"
t.settle()
t.ok(t.lua [[ return ned.picker.session().current ~= "picker.chip" ]], "the numbered chip callback needs a key")
t.keys "C-g"
t.keys "M-8"
t.settle()
t.eq(t.lua "return ned.picker.session().narrow", "e", "M-8 still selects Examples")
t.keys "M-9"
t.settle()
t.eq(t.lua "return ned.picker.session().narrow", "x", "M-9 selects Keymaps")
t.keys "M-1"
t.settle()
t.eq(t.lua "return ned.picker.session().narrow", "c", "the numbered key selects Commands")
t.keys "M-0"
t.settle()
t.eq(t.lua "return ned.picker.session().narrow", "*", "zero restores all kinds")
t.lua [[ ned.keys.set("picker:help-search", "<f6>", { cmd = "picker.chip_next",
           when = function(ctx) return ctx.keys == "<f6>" end }) ]]
t.settle()
t.ok(card():match(" Keymaps %d+ \n"), card())
t.keys "<f6>"
t.settle()
t.ok(t.lua [[ return ned.picker.session().narrow ~= nil ]], "the new shortcut chooses a kind")
t.keys "C-g"

finds("file.find", "command", "file.find")
finds("prompt.layout", "option", "prompt.layout")
finds("inactive regions", "option", "editing.inactive_regions")
finds([[=inactive\ regions]], "option", "editing.inactive_regions")
finds("editing.inactive_regions", "option", "editing.inactive_regions")
finds("C-x C-f", "key", "file.find")
finds("help-key", "face", "help-key")
finds("dir", "mode", "dir")
finds("ned.keymap.set", "lua", "ned.keymap.set")
finds("The leader and key hints", "guide", "The leader and key hints")
finds("root_markers", "example", "the markers that make a project's root")
finds("full-ide", "guide", "Languages")
finds("compare.layout", "guide", "Diffs")
finds("settings/menus.lua", "guide", "Keys")
for _, file in ipairs { "keys.lua", "modal.lua", "moving.lua", "my-scheme.lua" } do
  finds(file, "guide", "Keys")
  finds(file, "guide", "The leader and key hints")
end

t.keys "C-h C-h"
t.type "file.fi"
t.settle()
t.ok(row("command", "file.find"), card())
t.record_screens()
t.keys "n d"
t.settle()
local frames = t.screens()
t.ok(#frames > 0, "recorded the search edits")
for _, frame in ipairs(frames) do
  t.ok(frame:match("command +file%.find"), "a matching row disappeared while typing:\n" .. frame)
end
local commands, total = count "Commands", count "All"
t.ok(commands and commands >= 1 and total >= commands and total < all, ("Commands %s of All %s"):format(commands, total))
t.ok(card():find(" Faces 0 ", 1, true), "a kind without a match shows 0:\n" .. card())
local first
for line in card():gmatch "[^\n]+" do
  if line:find "^ %l" then
    first = line
    break
  end
end
t.ok(first and first:find " command +file%.find  Visit a file", "the exact match is the first row: " .. tostring(first))

t.keys "RET"
t.settle()
local help = t.buffer "Help" or ""
t.ok(help:find("file.find is ", 1, true), help)
t.ok(help:find("Related:", 1, true), "the namespace's names:\n" .. help)
