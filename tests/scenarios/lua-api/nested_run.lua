-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Nested commands share the outer invocation's undo step and propagate errors to the caller.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("test.inner", {
    doc = "Insert inner.",
    run = function(cx)
      cx.buffer:insert("inner")
      inner = { this = cx.this, origin = cx.origin, prefix = cx.prefix }
    end,
  })
  ned.command.define("test.outer", {
    doc = "Insert outer, then run test.inner.",
    run = function(cx)
      cx.buffer:insert("outer-")
      ned.command.run("test.inner")
      outer = { this = cx.this, origin = cx.origin, keys = cx.keys, prefix = cx.prefix, raw = cx.prefix_raw }
    end,
  })
  ned.command.define("test.args", {
    doc = "Insert its text argument.",
    args = { { text = "Text: " } },
    run = function(cx, text) cx.buffer:insert(text) end,
  })
  ned.command.define("test.call_args", {
    doc = "Run test.args with an argument.",
    run = function() ned.command.run("test.args", { "!" }) end,
  })
  ned.command.define("test.last", {
    doc = "Remember the previous command.",
    run = function(cx) last = cx.last end,
  })
  ned.command.define("test.declared", {
    doc = "Remember its declared arguments.",
    args = { "prefix_num", "prefix_raw", "active_region" },
    run = function(cx, n, raw, region) declared = { n = n, raw = raw, region = region } end,
  })
  ned.command.define("test.refuse", {
    doc = "Refuse with a user error.",
    run = function() ned.user_error("Nothing to do") end,
  })
  ned.command.define("test.nest_refuse", {
    doc = "Run test.refuse and catch its error.",
    run = function()
      local ok, e = pcall(ned.command.run, "test.refuse")
      nested = tostring(ok) .. "|" .. e.kind .. "|" .. e.message
    end,
  })
  ned.command.define("test.outer_refuse", {
    doc = "Run test.refuse without catching its error.",
    run = function() ned.command.run("test.refuse") end,
  })
  ned.command.define("test.keys_arg", {
    doc = "Remember its key sequence argument.",
    args = { "key_seq" },
    run = function(cx, keys) got_keys = keys end,
  })
  ned.command.define("test.region_arg", {
    doc = "Remember its region argument.",
    args = { "region" },
    run = function(cx, region) got_region = region end,
  })
  ned.command.define("test.custom", {
    doc = "Remember the value its custom resolver gives.",
    args = { { custom = function() return 6 * 7 end } },
    run = function(cx, n) got_custom = n end,
  })
  ned.command.define("test.typed", {
    doc = "Run commands with arguments of each declared kind.",
    run = function()
      ned.command.run("command.execute", { "test.inner" })
      ned.command.run("test.keys_arg", { "C-x  C-f" })
      local _, e = pcall(ned.command.run, "test.region_arg", { { 5, 2 } })
      backwards = e.kind
      _, e = pcall(ned.command.run, "command.execute", { "no.such.command" })
      unknown = e.kind
    end,
  })
  ned.keymap.set("global", "<f8>", "test.declared")
  ned.keymap.set("global", "<f9>", "test.nest_refuse")
  ned.keymap.set("global", "<f10>", "test.outer_refuse")
  ned.keymap.set("global", "<f11>", "test.typed")
  ned.keymap.set("global", "<f12>", "test.custom")
  ned.keymap.set("global", "<f5>", "test.outer")
  ned.keymap.set("global", "<f6>", "test.last")
  ned.keymap.set("global", "<f7>", "test.call_args")
]]
t.ok(ok, err)

t.keys "<f5>"
t.expect_text("scratch", "outer-inner")
t.eq(t.lua "return inner.this .. ' ' .. inner.origin", "test.inner lua")
t.eq(t.lua "return outer.this .. ' ' .. outer.origin .. ' ' .. outer.keys", "test.outer key <f5>")
t.eq(t.lua "return outer.prefix", 1, "no prefix argument: 1")
t.eq(t.lua "return outer.raw", nil)
t.keys "<f6>"
t.eq(t.lua "return last", "test.outer", "the outermost invocation is the last command")

t.lua "ned.buffer.current():undo(1)"
t.expect_text("scratch", "", "the nested command joined the outer undo node")

t.keys "C-u <f5>"
t.eq(t.lua "return outer.prefix", 4)
t.eq(t.lua "return outer.raw[1]", 4)
t.eq(t.lua "return inner.prefix", 4, "a nested invocation sees the outer prefix argument")

t.keys "<f7>"
t.expect_text("scratch", "outer-inner!", "the given arguments are not asked")

t.keys "<f9>"
t.eq(t.lua "return nested", "false|user|Nothing to do")
t.keys "<f10>"
t.expect_echo_match "^[^\n]-Nothing to do$"

t.keys "<f11>"
t.expect_text("scratch", "outer-inner!inner")
t.eq(t.lua "return inner.origin", "meta_x", "command.execute ran test.inner")
t.eq(t.lua "return got_keys", "C-x C-f")
t.eq(t.lua "return backwards", "invalid_argument")
t.eq(t.lua "return unknown", "not_found")

t.keys "<f12>"
t.eq(t.lua "return got_custom", 42)

t.keys "C-u C-u <f8>"
t.eq(t.lua "return declared.n", 16)
t.eq(t.lua "return declared.region", nil, "no active region")

t.keys "C-u C-u <f8>"
t.eq(t.lua "return declared.raw[1]", 16, "the raw prefix of C-u C-u")
t.keys "<f8>"
t.eq(t.lua "return declared.raw", nil, "no prefix: nil")
local ok2, err2 = t.config [[
  ned.command.define("test.cmd_arg", {
    doc = "Remember a command argument.",
    args = { { command = "Command: " } },
    run = function(cx, c) got_cmd = c end,
  })
  ned.command.define("test.async_custom", {
    doc = "Remember what an async custom resolver gives.",
    args = { { custom = function() return ned.buffer.current():text_fresh(0, 0) .. "async" end } },
    run = function(cx, v) got_async = v end,
  })
  ned.command.define("test.run_cmd_arg", {
    doc = "Run test.cmd_arg with a command.",
    run = function() ned.command.run("test.cmd_arg", { "test.inner" }) end,
  })
  ned.keymap.set("global", "<f3>", "test.run_cmd_arg")
  ned.keymap.set("global", "<f4>", "test.async_custom")
]]
t.ok(ok2, err2)
t.keys "<f3>"
t.eq(t.lua "return got_cmd", "test.inner", "a command argument by name")
t.keys "<f4>"
t.eq(t.lua "return got_async", "async")
