-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Navigating a shared listing leaves the other window in its original directory.

local t = ned.test
t.area_keys()

local function text()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local function goto_name(name)
  local s = text()
  local from = 1
  while true do
    local at = s:find(" " .. name .. "\n", from, true)
    assert(at, "no line of " .. name .. " in " .. s)
    if s:sub(at - 1, at - 1):match("%d") then
      t.lua(("ned.view.current():set_selections({ %d })"):format(at))
      return
    end
    from = at + 1
  end
end

local function at_point()
  return t.lua [[
    local v = ned.view.current()
    local text = v.buffer:text(0, v.buffer:len())
    local head = v:selections()[1].head
    return text:sub(head + 1, head + 8)
  ]]
end

local dir = t.file("nav/sub/inner.txt", "i\n"):match("^(.*)/sub/inner%.txt$")
t.file("nav/other.txt", "o\n")
t.file("nav/real/parent/target/deep.txt", "d\n")
t.file("nav/real/parent/sibling.txt", "s\n")
t.proc.run("mkdir", "-p", dir .. "/links/a/b")
local through = dir .. "/links/a/b/link"
local windows = t.lua [[ return ned.os ]] == "windows"
if windows then
  t.junction(through, dir .. "/real/parent/target")
else
  t.proc.run("ln", "-s", dir .. "/real/parent/target", through)
end

local name = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()

t.lua [[ ned.spawn(function() ned.command.run("window.split_right") end) ]]
t.settle()
goto_name "sub"
t.keys "i"
t.settle()
local shown = t.lua [[
  local names = {}
  for _, v in ipairs(ned.view.list()) do names[#names + 1] = v.buffer.name end
  table.sort(names)
  return table.concat(names, "|")
]]
t.ok(shown:find(name, 1, true), "the other window still shows the listing: " .. shown)
t.ok(text():find("  " .. dir .. "/sub:\n", 1, true), "this one lists sub: " .. text())
t.eq(t.buffer(name):match("^  ([^\n]*):\n"), dir, "and the first listing still lists its directory")
t.keys "h"
t.settle()

goto_name "sub"
t.lua [[ ned.spawn(function() ned.dir.refresh() end) ]]
t.keys "TAB"
t.settle()
t.ok(text():find("│[^\n]* inner%.txt\n"), "sub is expanded: " .. text())
goto_name "sub"
t.keys "TAB"
t.settle()
t.ok(not text():find("inner.txt", 1, true), "and folds again")

goto_name "other.txt"
t.lua [[ ned.spawn(function() ned.command.run("dir.details_toggle") end) ]]
t.settle()
t.eq(at_point(), "other.tx", "point on the name without details")
t.lua [[ ned.spawn(function() ned.command.run("dir.details_toggle") end) ]]
t.settle()
t.eq(at_point(), "other.tx", "and with them")

t.lua [[ ned.option.set("dir.dot_entries", true) ]]
t.lua(([[ ned.dir.open(%q) ]]):format(through))
t.settle()
t.expect_eza(text(), through, true, "the listing through the link", windows)

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
t.lua [[ ned.dir.open("sub") ]]
t.settle()
t.ok(text():find("  " .. dir .. "/sub:\n", 1, true), "sub of the current listing: " .. text())
