-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
h.status()
h.press "d p"
h.answer "a.txt"
h.answer "README.md"
local patch = t.buffer("diff: demo")
t.ok(patch:find("file changed", 1, true), patch)
h.press "D F"
t.eq(t.buffer("diff: demo"), patch, "the two operands are required")
h.press "C-g"
local at = assert(patch:find("+# Demo", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
h.press "E E"
h.eventually(function()
  return t.lua [[
    local names = {}
    for _, w in ipairs(ned.window.list()) do names[w.buffer.name] = true end
    return names["a.txt"] and names["README.md"]
  ]]
end, "compare opens the two selected paths")
h.press "Q"
h.press "d u"
for _, action in ipairs { "r", "f" } do
  h.press("D " .. action)
  t.ok(t.echo() ~= "No range to change", "only ranges can be reversed or switched")
  h.press "C-g"
end

h.press "D - U"
h.answer "0"
h.press "t"
h.press "D"
t.ok(t.lua([[return table.concat(ned.menu.args(), " "):find("--unified=0", 1, true) ~= nil]]),
  "a display toggle applies the new context")
h.press "C-g"

local function range()
  h.press "d r"
  h.answer "v1.0..main"
end
range()
h.press "D b"
local locked = t.lua "return ned.buffer.current().name"
range()
t.eq(t.lua("return ned.buffer.current().name"), "diff: demo")
h.press "D - U"
h.answer "1"
h.press "b"
local function check_lock(why)
  t.eq(t.lua("return ned.buffer.current().name"), locked)
  h.press "D"
  t.ok(t.lua([[return table.concat(ned.menu.args(), " "):find("--unified=1", 1, true) ~= nil]]), why)
  h.press "C-g"
end
check_lock("the existing lock uses the requested context")
range()
h.press "D b"
check_lock("reopening without edits keeps the lock's context")

if t.windows then return end
t.symlink("a.txt", h.dir .. "/first-link")
t.symlink("README.md", h.dir .. "/second-link")
h.press "d p"
h.answer "first-link"
h.answer "second-link"
at = assert(t.buffer("diff: demo"):find("+README.md", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
h.press "E E"
h.eventually(function()
  return t.lua [[
    local links = {}
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.read_only then links[w.buffer:text()] = true end
    end
    return links["a.txt"] and links["README.md"]
  ]]
end, "links compare their literal contents in read-only buffers")
