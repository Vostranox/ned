-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- ext: proc
-- Large Lua RPC replies keep the editor responsive and cancellation reaches the caller.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
server.open()
local big = t.file("answer.json", '"' .. ("a"):rep(10 * 1024 * 1024) .. '"')
local dense = t.file("dense.json", "[" .. ("1,"):rep(119999) .. "2]")
server.start({"--log-requests", "--answer", "x/dense=" .. dense, "--answer", "x/big=" .. big,
  "--stall", "textDocument/definition=600000"})
-- Start the poll measurement after loading the key scheme and starting the server.
-- The stall count used by server.check() still covers server startup.
t.ext("lsp", "reset_worst")
t.lua [[
  ned.spawn(function()
    local items = ned.lsp.request(ned.buffer.current(), "x/dense", {})
    _G.dense_ok = #items == 120000 and items[120000] == 2
  end)
]]
server.wait(function() return t.lua "return _G.dense_ok" end, "dense 240001-byte result")
local poll = t.lua "return ned.perf.report().core.worst_poll_ms"
t.ok(poll < 50, "dense result poll took " .. poll .. " ms")
server.check()
t.lua [[
  ned.spawn(function()
    local ok, err = pcall(ned.lsp.request, ned.buffer.current(), "ned-test/largeError", {})
    _G.error_size = ok and -1 or #tostring(err)
  end)
]]
server.wait(function() return t.lua "return _G.error_size ~= nil" end, "bounded remote error")
local size = t.lua "return _G.error_size"
t.ok(size > 0 and size < 8192, "error size " .. size)
t.lua [[
  ned.spawn(function()
    local ok, err = pcall(ned.lsp.request, ned.buffer.current(), "x/big", {})
    _G.refused = ok and "unexpected success" or tostring(err)
  end)
]]
local published = t.publishes()
t.type "z"
t.advance(250)
t.ok(t.publishes() > published and t.screen():find("zfn", 1, true), "input during the large reply")
server.wait(function() return t.lua "return _G.refused ~= nil" end, "Lua size limit")
local why = t.lua "return _G.refused"
t.ok(why:find("test-indexer reply to x/big is too large for Lua", 1, true), why)
t.lua [[
  ned.command.define("test.ask", {
    doc = "Ask for a stalled definition.",
    run = function(cx)
      local ok, err = pcall(ned.lsp.request, cx.buffer, "textDocument/definition", {})
      if not ok then
        ask_error = err.kind
        error(err)
      end
    end,
  })
]]
local before = server.stats()
server.command("test.ask")
t.advance(250)
t.ok(t.screen():find("Waiting for test-indexer", 1, true), t.screen())
server.wait_for_request(before, "textDocument/definition")
t.keys "C-g"
server.wait(function() return server.stats().cancelled > before.cancelled end, "quit cancelled the Lua request")
t.eq(t.lua "return ask_error", "cancelled", "the cancellation survives the Lua boundary")
server.check()
