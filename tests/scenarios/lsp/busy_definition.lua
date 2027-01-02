-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- ext: proc
-- A late definition reply cannot override an index jump after timeout or cancellation.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
local uri = server.open()
local late = ('{"uri":"%s","range":{"start":{"line":1,"character":3},"end":{"line":1,"character":7}}}'):format(uri)
server.start({"--log-requests", "--ignore-cancel", "--stall", "textDocument/definition=1200",
  "--answer", "textDocument/definition=" .. late,
  "--capability", "documentSymbolProvider=true", "--stall", "textDocument/documentSymbol=600000"})
local stats = server.stats()
server.fallback()
local after = server.stats()
t.ok(after.cancelled > stats.cancelled, "the timed out RPC was cancelled")
t.eq(after.requested["textDocument/documentSymbol"], stats.requested["textDocument/documentSymbol"],
  "the fallback did not query the same server for outlines")
server.wait(function() return server.stats().delayed_success == 1 end, "successful late reply")
t.advance(100)
t.eq(t.lua "return ned.view.current():selections()[1].head", 3, "late success cannot replace the index jump")
server.check()
t.lua "ned.opt.lsp.request_timeout_ms = 3000"
server.cancel_definition(after)
server.wait(function() return server.stats().cancelled > after.cancelled end, "quit cancelled the definition")
