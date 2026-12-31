-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch

-- Renaming a visited file moves its watch to the new path.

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

local old = t.file("ren/f.txt", "one\n")
local dir = old:match("^(.*)/f%.txt$")
local new = dir .. "/g.txt"
t.open "ren/f.txt"
t.ok(t.ext("watch", "wait_idle"), "the file is watched")
t.settle()

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
goto_name("f.txt")
t.keys "R"
t.keys(string.rep("DEL ", #(dir .. "/")))
t.type(new)
t.keys "M-RET"
t.settle()
t.ok(t.ext("watch", "wait_idle"), "the new path is watched")
t.settle()
t.expect_text("g.txt", "one\n")

t.file("ren/g.txt", "two\n")
t.ext("watch", "inject", new, "modified")
t.ok(t.ext("watch", "wait_idle"), "the hub passed the change on")
t.settle()
t.expect_text("g.txt", "two\n")

t.file("ren/f.txt", "three\n")
t.ext("watch", "inject", old, "modified")
t.ok(t.ext("watch", "wait_idle"))
t.settle()
t.expect_text("g.txt", "two\n")
