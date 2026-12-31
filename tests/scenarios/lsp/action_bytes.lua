-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Code action requests omit oversized diagnostics to stay within the context budget.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
local uri = server.open()
-- Use a direct key to exclude picker startup from the timing.
t.lua [[ ned.keymap.set("global", "<f9>", "lsp.code_actions") ]]
server.start({"--log-requests", "--capability", "codeActionProvider=true",
              "--answer", "textDocument/codeAction=[]"})
t.lua(([[
  ned.spawn(function()
    ned.lsp.request(ned.buffer.current(), "ned-test/publish", {
      uri = %q, diagnostics = {{message = "large fix", severity = 1,
        range = {start = {line = 0, character = 0}, ["end"] = {line = 0, character = 2}},
        data = {fix = ("\n"):rep(150000)}}}
    })
  end)
]]):format(uri))
server.wait(function()
  return t.lua "return #ned.lsp.diagnostics.get(ned.buffer.current()) == 1"
end, "single oversized diagnostic")
t.lua "ned.view.current():set_selections({0})"
t.keys "<f9>"
server.wait(function() return t.echo() == "No code actions here" end, "bounded code action")
t.lua [[
  ned.spawn(function()
    local ok, requests = pcall(ned.lsp.request, ned.buffer.current(), "ned-test/requests", {})
    _G.large_context = ok and #requests[#requests].params.context.diagnostics or -1
  end)
]]
server.wait(function() return t.lua "return _G.large_context ~= nil" end, "bounded context")
t.eq(t.lua "return _G.large_context", 0, "oversized diagnostic omitted on the wire")
server.check()
