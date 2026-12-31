-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Space-local buffer lists track ownership as buffers move between spaces.

local t = ned.test
t.scheme "ned-adv360"
t.inline_prompts()
t.lua [[ ned.opt.space.buffers = "own" ]]

local function buffer()
  return t.lua "return ned.buffer.current().name"
end
local function space()
  return t.lua "return ned.space.current().name"
end
local function candidates()
  return t.lua "local s = ned.picker.session() return s and s.inline" or ""
end
local function switcher_lists(name)
  t.keys "C-x b"
  t.settle()
  local listed = candidates():find(name, 1, true) ~= nil
  t.keys "C-g"
  return listed
end
local function holds(space_name, name)
  return t.lua(([[
    for _, s in ipairs(ned.space.list()) do
      if s.name == %q then
        for _, b in ipairs(s.buffers) do if b == %q then return true end end
      end
    end
    return false
  ]]):format(space_name, name))
end

t.file("a.txt", "alpha\n")
t.file("b.txt", "beta\n")
t.open "a.txt"
t.keys "M-x space.new RET"
t.type "work"
t.keys "RET"
t.open "b.txt"
t.eq(space(), "work")
t.ok(holds("work", "b.txt") and not holds("work", "a.txt"), "work holds what it opened")
t.ok(holds("main", "a.txt") and not holds("main", "b.txt"), "main holds what it opened")
t.ok(switcher_lists "b.txt", "the switcher lists the space's b.txt")
t.ok(not switcher_lists "a.txt", "and not main's a.txt: " .. candidates())

t.keys "C-x b"
t.settle()
t.eq(t.lua("return ned.picker.session().current"), "b.txt")
t.keys "RET"
t.eq(buffer(), "b.txt", "empty Return stays in work")

t.lua [[ ned.opt.space.buffers = "shared" ]]
t.keys "C-x C-b"
t.settle()
local shared = t.buffer("Buffer List")
t.ok(shared:find("b.txt", 1, true) < shared:find("a.txt", 1, true), shared)
t.lua [[ ned.opt.space.buffers = "own" ]]
t.settle()
local list = t.buffer("Buffer List") or ""
t.ok(list:find("b.txt", 1, true) and not list:find("a.txt", 1, true), "C-x C-b lists work's own: " .. list)
t.eq(buffer(), "Buffer List")
t.keys "C-x o C-x 1"

t.keys "M-x space.add_buffer RET"
t.settle()
t.ok(candidates():find("a.txt", 1, true), "add_buffer offers the buffers work does not hold")
t.type "a.txt"
t.keys "RET"
t.settle()
t.ok(holds("work", "a.txt") and holds("main", "a.txt"), "a.txt is in both spaces")
t.ok(switcher_lists "a.txt", "and work lists it now")

t.eq(buffer(), "b.txt")
t.keys "M-x space.move_buffer RET RET"
t.type "main"
t.keys "RET"
t.settle()
t.ok(holds("main", "b.txt") and not holds("work", "b.txt"), "b.txt moved to main")
t.ok(buffer() ~= "b.txt", "work's window shows another buffer: " .. buffer())
t.ok(not switcher_lists "b.txt", "work no longer lists it")

t.keys "M-x space.switch RET RET"
t.settle()
t.eq(space(), "main")
t.ok(switcher_lists "b.txt", "main lists b.txt")

t.keys "M-x space.remove_buffer RET"
t.type "b.txt"
t.keys "RET"
t.settle()
t.expect_echo_match "only space"
t.ok(holds("main", "b.txt"), "the last space still lists it")
t.ok(t.buffer("b.txt") == "beta\n", "but not killed")

t.file("c.txt", "gamma\n")
t.file("d.txt", "delta\n")
t.keys "M-x space.switch RET RET"
t.settle()
t.eq(space(), "work")
t.open "c.txt"
t.open "d.txt"
t.lua [[ ned.space.move_buffer(ned.buffer.get("c.txt"), "main") ]]
t.lua [[ ned.space.move_buffer(ned.buffer.get("d.txt"), "main") ]]
t.settle()
t.ok(buffer() ~= "c.txt" and buffer() ~= "d.txt", "work's window shows its own buffer: " .. buffer())
t.ok(not holds("work", "c.txt") and not holds("work", "d.txt"), "both moves stay")

t.lua [[ ned.opt.recent_files.exclude = {} ]]
t.open(t.file("off-list.txt", "recent\n"))
t.lua [[ ned.spawn(function() ned.buffer.current():kill() end) ]]
t.settle()
local here = buffer()
t.lua [[ ned.opt.buffers.visibility = { file = "hidden", scratch = "hidden", tool = "hidden" } ]]
t.keys "C-/ C-x b"
t.settle()
t.ok(t.lua("return ned.picker.session() ~= nil and ned.picker.session().current == nil"))
t.keys "RET"
t.settle()
if t.lua("return ned.picker.session() ~= nil") then t.keys "C-g" end
t.eq(buffer(), here)
t.keys "C-/ C-x b"
t.type "off-list.txt"
t.settle()
t.ok(t.lua("return ned.picker.session().current"):find("off-list.txt", 1, true))
t.keys "C-g"
