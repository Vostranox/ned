-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Repeated server crashes exhaust the restart budget and leave index lookup available.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
server.open()
server.start({"--stall", "initialize=500", "--crash-after-initialize"}, "initializing")
server.wait(function() return server.phase() == "failed" end, "retry budget exhausted")
t.ok((t.echo() or ""):find("test-indexer failed", 1, true) and t.echo():find("code 3", 1, true),
  "the server and last error are visible\n" .. t.screen())
local log = t.lua [[local b = ned.lsp.log("test-indexer"); return b:text(0, b:len())]]
for i, delay in ipairs({"250ms", "500ms", "1s"}) do
  t.ok(log:find("retry " .. i .. "/3 in " .. delay, 1, true), log)
end
local _, opened = log:gsub("textDocument/didOpen", "")
t.ok(opened <= 4, "no more than one open per connection")
t.lua [[
  local v = ned.view.current()
  v:set_selections({v.buffer:pos {line=2, col=13}})
]]
t.keys "M-."
server.wait(function() return (t.echo() or ""):find("from the index", 1, true) end, "fallback after failure")
t.eq(t.lua "return ned.view.current():selections()[1].head", 3)
t.eq(server.phase(), "failed", "a lookup does not spend another restart")
server.check()
