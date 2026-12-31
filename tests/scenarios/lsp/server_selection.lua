-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Moving to another server during shutdown keeps that server selected when the list shrinks.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
server.open()
local release = t.file("release", "")
assert(os.remove(release))
server.start({"--hold", "shutdown=" .. release})
for _, project in ipairs({"middle", "last"}) do
  t.file(project .. "/.project", "")
  local name = project .. ".rs"
  t.open(t.file(project .. "/" .. name, "fn go() {}\n"))
  server.wait(function()
    return t.lua("return ned.buffer.current().name") == name and server.phase() == "running"
  end, project)
end

server.command("lsp.list")
local function rows()
  local _, count = (t.buffer("lsp servers") or ""):gsub("\n", "")
  return count
end
server.wait(function() return rows() == 4 end, "three servers and a heading")
t.keys "k"
t.eq(t.lua [[ return ned.lsp.server(ned.buffer.get("main.rs")) == nil ]], true)
t.eq(rows(), 4, "shutdown is still pending")
t.lua [[ local v = ned.view.current(); v:set_selections({v.buffer:pos {line=3, col=0}}) ]]
t.file("release", "")
server.wait(function() return rows() == 3 end, "first server stopped")
t.keys "k"
t.eq(t.lua [[ return ned.lsp.server(ned.buffer.get("middle.rs")) == nil ]], true)
t.eq(t.lua [[ return ned.lsp.server(ned.buffer.get("last.rs")).status ]], "running")
