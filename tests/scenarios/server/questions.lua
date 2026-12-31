-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Exit questions depend on whether the user closes a frame or stops the server.
-- ext: api, pointer

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.server.persistent = false ]]
t.api.start()
local me = t.api.client { class = "user" }
local confirm_exit = "Really exit " .. t.lua("return ned.opt.frame.title") .. "? (y or n)"

local function asks(question, frame)
  local screen = frame and t.ext("pointer", "screen", frame) or t.screen()
  return screen:gsub("\n", ""):find(question, 1, true) ~= nil, screen
end

t.keys "C-x 5 0"
t.settle()
t.expect_echo_match "sole visible or iconified frame"
t.eq(#t.api.call(me, "frame.list", {}).frames, 1, "the sole frame stays")

t.keys "C-x C-c"
t.settle()
t.ok(asks(confirm_exit), "the confirmation is asked")
t.keys "n"
t.settle()
t.eq(#t.api.call(me, "frame.list", {}).frames, 1, "no keeps the editor and its frame")

local second = t.api.call(me, "frame.new", {})
t.eq(second.status, "opened")
local function current()
  for _, frame in ipairs(t.api.call(me, "frame.list", {}).frames) do
    if frame.current then
      return frame.id
    end
  end
end
local first
for _, frame in ipairs(t.api.call(me, "frame.list", {}).frames) do
  if frame.id ~= second.frame then
    first = frame.id
  end
end
t.keys "C-x 5 o"
t.settle()
t.expect_echo_match "Raising the window of"
t.eq(#t.api.call(me, "frame.list", {}).frames, 2)
t.eq(current(), second.frame, "the focus stays with the new frame until the raised window has it")
t.ext("pointer", "focus", first, true)
t.ext("pointer", "focus", second.frame, false)
t.eq(current(), first, "the raised window reported the focus: the core's follows")
t.ext("pointer", "focus", first, false)
t.ext("pointer", "focus", second.frame, true)
t.eq(current(), second.frame)
t.open(t.file("local.txt", "saved\n"))
t.lua [[
  ned.buffer.current():insert("changed ")
  ned.spawn(function() ned.command.run("buffer.kill_current") end)
]]
t.settle()
t.ok(asks("local.txt modified", second.frame))
t.ext("pointer", "focus", second.frame, false)
t.ext("pointer", "focus", first, true)
t.keys "y"
t.settle()
t.expect_text("local.txt", "changed saved\n")
t.ext("pointer", "focus", first, false)
t.ext("pointer", "focus", second.frame, true)
t.settle()
t.ok(asks("local.txt modified", second.frame))
t.keys "y"
t.settle()
t.eq(t.lua [[ return ned.buffer.get("local.txt") == nil ]], true)
t.keys "C-x 5 0"
t.settle()
t.eq(#t.api.call(me, "frame.list", {}).frames, 1)

t.lua [[ ned.opt.server.persistent = true ]]
t.lua [[ ned.spawn(function() ned.command.run("server.exit") end) ]]
t.settle()
t.ok(asks(confirm_exit), "the confirmation is asked")
t.keys "n"
t.settle()
t.eq(#t.api.call(me, "frame.list", {}).frames, 1, "no keeps the server")
t.keys "C-x 5 0"
t.settle()
listed = t.api.call(me, "frame.list", {})
t.eq(#listed.frames, 0, "a persistent server parks its last frame")
t.ok(listed.parked)

t.eq(t.api.call(me, "frame.new", {}).frame, listed.parked, "the parked frame came back")
t.keys "C-z"
t.settle()
t.ok(not (t.echo() or ""):find("undefined", 1, true), "C-z runs frame.suspend")
t.eq(#t.api.call(me, "frame.list", {}).frames, 1)

local asking = t.api.call(me, "frame.new", {}).frame
local other = t.api.call(me, "frame.new", {}).frame
t.ext("pointer", "focus", other, false)
t.ext("pointer", "focus", asking, true)
t.ext("pointer", "focus", asking, false)
t.lua [[ ned.on("exit", function() exited = true end) ]]
t.lua [[ ned.spawn(function() ned.command.run("server.exit") end) ]]
t.settle()
t.ext("pointer", "focus", other, true)
t.settle()
t.ok(asks(confirm_exit, asking) and not asks(confirm_exit, other), "the question shows in the window asking only")
t.keys "y"
t.settle()
t.ok(t.lua "return exited", "y typed in the other window answered the question: " .. tostring(t.echo()))
