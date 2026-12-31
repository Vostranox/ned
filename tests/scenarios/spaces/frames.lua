-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Frames can share a space. Its layout survives when the last frame switches away.
-- ext: api

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.server.persistent = true ]]
t.api.start()
local me = t.api.client { class = "user" }

local function frames()
  return t.lua [[
    local out = {}
    for _, f in ipairs(ned.frame.list()) do out[#out + 1] = f end
    return #out
  ]]
end
local function space_of(index)
  return t.lua(("return ned.space.current(ned.frame.list()[%d]).name"):format(index))
end
local function tabs_of(index)
  return t.lua(("return ned.frame.list()[%d].tabs"):format(index))
end

t.file("a.txt", "alpha\n")
t.open "a.txt"
t.keys "M-x space.new RET"
t.type "work"
t.keys "RET"
t.settle()
t.open "a.txt"
t.keys "C-x t 2"
t.eq(tabs_of(1), 2, "work has two tabs in the first frame")

local second = t.api.call(me, "frame.new", {})
t.eq(second.status, "opened")
t.settle()
t.eq(frames(), 2)
t.eq(space_of(2), "work", "the new frame shows its frame's space")
t.eq(t.lua "return ned.space.current().frames", 2, "two frames show work")
t.eq(tabs_of(2), 1, "with windows of its own")
t.ok(t.lua [[
  local held = {}
  for _, b in ipairs(ned.space.current(ned.frame.list()[2]).buffers) do held[b] = true end
  return held["a.txt"] == true
]], "both list its buffers")

t.lua [[ ned.space.switch("main", ned.frame.list()[1]) ]]
t.eq(space_of(1), "main")
t.keys "M-x space.switch RET"
t.type "main"
t.keys "RET"
t.settle()
t.eq(space_of(2), "main", "the second frame shows main too")
t.lua [[ ned.space.switch("work", ned.frame.list()[1]) ]]
t.eq(tabs_of(1), 1, "work kept the layout of the frame that left it last")

t.keys "M-x space.kill RET"
t.type "work"
t.keys "RET"
t.settle()
t.eq(#t.lua "return ned.space.list()", 1, "work is gone")
t.eq(space_of(1), "main", "its frame shows the space used last")
t.ok(t.buffer("a.txt") == "alpha\n", "its buffers stay")
t.keys "M-x space.kill RET RET"
t.settle()
t.expect_echo_match "sole space"
