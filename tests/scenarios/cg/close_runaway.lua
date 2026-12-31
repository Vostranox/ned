-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An interrupt reaches the running coroutine during a close or after a refused close.
-- requires: lua54 (`<close>`, `coroutine.close`)

local t = ned.test
t.area_keys()
t.config [[
  local runaway = { __close = function() while true do end end }
  ned.command.define("test.close_on_exit", {
    doc = "Leave a block whose close handler spins.",
    run = function()
      do
        local guard <close> = setmetatable({}, runaway)
      end
    end,
  })
  ned.command.define("test.close_coroutine", {
    doc = "Close a coroutine whose close handler spins.",
    run = function()
      local co = coroutine.create(function()
        local guard <close> = setmetatable({}, runaway)
        coroutine.yield()
      end)
      coroutine.resume(co)
      coroutine.close(co)
    end,
  })
  ned.command.define("test.close_running", {
    doc = "Close the resuming coroutine, catch the error, then spin.",
    run = function()
      local outer
      outer = coroutine.create(function()
        local inner = coroutine.wrap(function()
          closed = pcall(coroutine.close, outer)
          while true do end
        end)
        inner()
      end)
      coroutine.resume(outer)
    end,
  })
  ned.command.define("test.ok", { doc = "Insert ok.", run = function(cx) cx.buffer:insert("ok") end })
  ned.keymap.set("global", "<f5>", "test.close_on_exit")
  ned.keymap.set("global", "<f6>", "test.close_coroutine")
  ned.keymap.set("global", "<f7>", "test.close_running")
  ned.keymap.set("global", "<f8>", "test.ok")
]]
for _, key in ipairs { "<f5>", "<f6>", "<f7>" } do
  local cg = t.interrupt_when_busy(30)
  t.keys(key)
  t.expect_stopped_within(cg, 50)
  t.expect_echo "Cancelled"
end

t.eq(t.lua "return closed", false, "closing the resuming coroutine failed")
t.eq(t.lua "return 40 + 2", 42, "the VM answers")
t.keys "<f8>"
t.expect_text("scratch", "ok")
