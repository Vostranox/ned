-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Repeated buffer switches alternate between recent eligible buffers in the selected window.

local t = ned.test
t.scheme "ned-adv360"
local check = dofile(t.root() .. "/tests/scenarios/switchers/support/layouts.lua")
for _, name in ipairs { "mru-a", "mru-b", "mru-c" } do t.open(t.file(name, name .. "\n")) end

t.lua [[
  main = ned.window.current()
  side = ned.display_buffer(ned.buffer.get("mru-c"), "side", { side = "right", width = 28, dedicated = true, select = false })
]]
check("buffer.switch", function()
  -- The two more recent alternatives are visible in the side window or hidden.
  for _, name in ipairs { "mru-a", "mru-b", "mru-c", "scratch", "mru-a" } do
    t.lua(("main:set_buffer(ned.buffer.get(%q))"):format(name))
    t.settle()
  end
  t.eq(t.lua("return side.buffer.name"), "mru-c")
  return "mru-b"
end, function(name)
  t.eq(t.lua("return main.buffer.name"), name)
end)

for _, expected in ipairs { "mru-a", "mru-b" } do
  t.keys "C-x b RET"
  t.settle()
  t.eq(t.lua("return main.buffer.name"), expected)
end

t.open(t.file("pos.txt", "one\ntwo\n"))
t.keys "C-x b mru-a RET C-x b pos.txt:2:2 RET"
t.settle()
t.eq(t.lua("return main.buffer.name"), "pos.txt")
t.eq(t.lua("return main:selections()[1].head"), 5)

t.file("repo/.project", "")
local readme = t.file("repo/README", "one\ntwo\n")
t.open(readme)
t.open(t.file("repo/doc/README", "another file\n"))
t.open(t.file("repo/src/main.rs", "fn main() {}\n"))
t.keys "C-x b"
t.type(readme .. ":2:2")
t.keys "RET"
t.settle()
t.eq(t.lua("return main.buffer.path"), readme)
t.eq(t.lua("return main:selections()[1].head"), 5)
