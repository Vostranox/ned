-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Redefining a modal state changes only the supplied fields and preserves other layers.

local t = ned.test
t.area_keys()
t.config [[
  ned.modal.initial_state { plain = "normal" }
  entered = 0
  hook = ned.modal.state { name = "insert", on_enter = function() entered = entered + 1 end, map = {} }
]]
t.type "hello"
t.eq(t.lua "return ned.modal.current()", "normal")
t.lua 'ned.modal.enter("insert")'
local info = t.lua "return ned.modal.info()"
t.eq(info.state, "insert")
t.eq(info.kind, "insert", "still an inserting state")
t.eq(info.insert_start, 5, "so entering it starts an insert session")
t.eq(info.cursor, "bar", "with its bar cursor")
t.eq(info.ime, true, "and the IME")
t.eq(t.lua "return entered", 1, "the new hook ran")

t.lua 'ned.modal.enter("normal")'
t.lua "hook:remove()"
t.lua 'ned.modal.enter("insert")'
t.eq(t.lua "return entered", 1, "removed: the built-in insert is back, without the hook")
t.eq(t.lua "return ned.modal.info().kind", "insert")
t.lua "hook:remove()"

local function try(code)
  return t.lua(("local ok, err = pcall(function() %s end) return ok and 'accepted' or tostring(err)"):format(code))
end
t.eq(try 'ned.modal.state { name = "copy", keys = {} }', "accepted", "`keys` is `map`'s alias")
t.eq(t.lua "return ned.modal.info().state", "insert", "defining another state changes no buffer")
local both = try 'ned.modal.state { name = "copy", map = {}, keys = {} }'
t.ok(both:find("give `map` or `keys`, not both", 1, true), both)

t.lua [[
  local function mark(value) return function() marked = value end end
  for _, name in ipairs { "base", "older", "newer" } do
    ned.command.define("test." .. name, { doc = "Mark this layer.", run = mark(name) })
  end
  base = ned.keymap.set("insert", "<f9>", "test.base")
  function overlap(anonymous)
    local function layer(name)
      local target = anonymous and mark(name) or "test." .. name
      return ned.modal.state { name = "insert", map = { ["<f9>"] = target } }
    end
    older, newer = layer("older"), layer("newer")
  end
]]
local function hit(want)
  t.lua "marked = nil"
  t.keys "<f9>"
  t.eq(t.lua "return marked", want)
end
for _, anonymous in ipairs { false, true } do
  local layers = "overlap(" .. tostring(anonymous) .. ")"
  t.lua(layers)
  hit("newer")
  t.lua "older:remove()"
  hit("newer")
  t.lua "newer:remove()"
  hit("base")
  t.lua(layers)
  t.lua "newer:remove()"
  hit("older")
  t.lua "older:remove()"
  hit("base")
end
