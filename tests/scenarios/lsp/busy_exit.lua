-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- A hung server restart must still allow the editor to exit on time.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
server.open()
server.start({"--hang", "--stall", "textDocument/definition=600000"})
server.command("lsp.restart")
server.wait(function() return server.phase() == "restarting" end, "hung restart")
server.check()
t.lua [[
  ned.opt.exit.confirm = false
  ned.keys.unset("global", "C-x C-c")
  ned.keys.set("global", "<f7>", "editor.exit")
]]
t.eq(t.ext("lsp", "exit").phase, "Stopped", "exit stays within the deadline and the supervisor ends")
