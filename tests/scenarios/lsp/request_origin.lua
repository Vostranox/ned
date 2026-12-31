-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Late language server replies must still belong to the original request and selection.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
local uri = server.open()
local fix = ([=[[{"title":"Replace the name","kind":"quickfix","edit":{"changes":{"%s":[
  {"range":{"start":{"line":0,"character":3},"end":{"line":0,"character":8}},"newText":"beta"}
]}}}]]=]):format(uri)
server.start({"--log-requests", "--capability", "codeActionProvider=true",
              "--capability", "hoverProvider=true", "--capability", "renameProvider=true",
              "--stall", "textDocument/rename=900",
              "--stall", "textDocument/codeAction=800", "--answer", "textDocument/codeAction=" .. fix,
              "--stall", "textDocument/hover=700", "--answer", 'textDocument/hover={"contents":"late documentation"}'})

server.command("lsp.code_action_organize_imports")
server.wait(function() return t.echo() == "No code actions here" end, "the unrelated quick fix to be skipped")
t.eq(t.buffer("main.rs"), "fn alpha() {}\nfn main() { alpha(); }\n")

server.command("lsp.code_action_quickfix")
server.wait(function() return t.screen():find("Waiting for test-indexer", 1, true) end, "the action request")
t.advance(250)
t.type "// note\n"
t.advance(250)
server.wait(function() return t.buffer("main.rs"):find("beta", 1, true) end, "the edit")
t.eq(t.buffer("main.rs"), "// note\nfn beta() {}\nfn main() { alpha(); }\n", "edit follows the original range")

t.lua "ned.view.current():set_selections({12})"
server.command("lsp.hover")
server.wait(function() return t.screen():find("Waiting for test-indexer", 1, true) end, "the hover request")
t.advance(250)
t.keys "C-f"
server.wait(function() return not t.screen():find("Waiting for test-indexer", 1, true) end, "the delayed hover")
t.eq(t.lua "return ned.view.current():selections()[1].head", 13, "motion keeps its position")
t.ok(not t.screen():find("late documentation", 1, true), "old documentation stays closed")
server.command("lsp.rename")
server.wait(function() return t.screen():find("Rename", 1, true) end, "the rename prompt")
t.type "gamma"
t.keys "RET"
server.wait(function() return t.screen():find("Waiting for test-indexer (rename)", 1, true) end, "rename progress")
t.advance(250)
t.keys "C-g"
t.settle()
t.ok(not t.screen():find("Waiting for test-indexer", 1, true), "quit clears progress")
t.ok(t.buffer("main.rs"):find("fn beta()", 1, true), "quit preserves the original name")
server.check()
