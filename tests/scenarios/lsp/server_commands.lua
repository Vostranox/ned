-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Manually started servers follow project boundaries and release all buffers when stopped.

local t = ned.test
t.area_keys()

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function server_of(name)
  return t.lua(([[ local s = ned.lsp.server(ned.buffer.get(%q))
                   return s and (s.name .. " " .. s.status) ]]):format(name))
end

local function diagnostics_of(name)
  return t.lua(("return #ned.lsp.diagnostics.get(ned.buffer.get(%q))"):format(name))
end

local function switch(name)
  t.lua(("ned.view.current():set_buffer(ned.buffer.get(%q))"):format(name))
end

local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
end

local fake = t.lsp.server()
t.lua(([[ ned.lsp.register { name = "fake-a", modes = { "rust" }, cmd = { %q } }
          ned.lsp.register { name = "fake-b", modes = { "rust" }, cmd = { %q, "--encoding", "utf-16" } } ]])
  :format(fake, fake))
t.lua [[
  ned.config.eval([=[
    ned.lsp.register { name = "fake-b", modes = { "unused" }, cmd = { "unused" } }
  ]=], { name = "override" })
  ned.config.eval("", { name = "override" })
]]
t.eq(t.lua "return ned.opt.lsp.enable", false, "servers start only by hand")

t.file(".project", "")
local main = t.file("src/main.rs", "fn main() {}\n")
local lib = t.file("src/lib.rs", "pub fn lib() {}\n")
local util = t.file("src/util.rs", "pub fn util() {}\n")
t.file("other/.project", "")
local other = t.file("other/x.rs", "fn x() {}\n")
local project = (main:match("([^/]+)/src/main%.rs$"):gsub("%p", "%%%0"))

t.open(lib)
t.open(main)
t.settle()
t.eq(server_of("main.rs"), nil, "no server with lsp.enable off")

run "lsp.start"
wait_for(function() return t.screen():find("More than one server executable available", 1, true) end, "the choice")
t.type "fake-a"
t.keys "RET"
wait_for(function() return server_of("main.rs") == "fake-a running" end, "the chosen server")
wait_for(function() return server_of("lib.rs") == "fake-a running" end, "the project's open buffer")
t.expect_messages("^%[lsp%] fake%-a now manages rust buffers in .*" .. project .. "$")
t.open(util)
wait_for(function() return server_of("util.rs") == "fake-a running" end, "a buffer visited later")
t.open(other)
t.settle()
t.eq(server_of("x.rs"), nil, "another project stays without a server")
wait_for(function() return diagnostics_of("main.rs") > 0 end, "the server's diagnostics")

switch "main.rs"
run "lsp.stop"
t.settle()
for _, name in ipairs({ "main.rs", "lib.rs", "util.rs" }) do
  t.eq(server_of(name), nil, name .. " released")
end
t.eq(diagnostics_of("main.rs"), 0, "the server's diagnostics are gone")
t.expect_echo_match("^%[lsp%] Stopping fake%-a")
local later = t.file("src/later.rs", "fn later() {}\n")
t.open(later)
t.proc.run("sleep", "0.2")
t.settle()
t.eq(server_of("later.rs"), nil, "stopped, the project is no longer managed")
switch "main.rs"
t.ok(not (t.buffer("Messages") or ""):find("[Ee]rror"), "no error")

run "lsp.restart"
t.expect_echo("No language server manages this buffer (lsp.start)")
run "lsp.start"
wait_for(function() return t.screen():find("More than one server executable available", 1, true) end, "the choice")
t.keys "RET"
wait_for(function() return server_of("main.rs") == "fake-b running" end, "the first choice")
run "lsp.restart"
wait_for(function() return (t.buffer("Messages") or ""):find("[lsp] restarted fake-b", 1, true) end, "restart acknowledged")
wait_for(function() return server_of("main.rs") == "fake-b running" end, "the restarted server")

switch "x.rs"
t.keys "C-u"
run "lsp.start"
wait_for(function()
  return (t.lua "return ned.buffer.current():text()"):find("Enter program to execute", 1, true)
end, "the command prompt")
t.keys "C-a C-k"
t.type(fake .. " --encoding utf-32")
t.keys "RET"
wait_for(function() return server_of("x.rs") == "ned-test-lsp running" end, "the typed server")

run "lsp.list"
wait_for(function() return (t.buffer("lsp servers") or ""):find("ned-test-lsp", 1, true) end, "the list")
local listed = t.buffer("lsp servers")
t.ok(listed:find("fake%-b +4 +running +[^\n]*" .. project .. "\n"), listed)
t.ok(listed:find("ned%-test%-lsp +1 +running +[^\n]*other\n"), listed)
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 3, col = 1 } }) ]]
t.keys "RET"
t.eq(t.lua "return ned.buffer.current().name", "lsp log: ned-test-lsp", "RET visits the server's log")
run "lsp.list"
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 3, col = 1 } }) ]]
t.keys "k"
t.eq(server_of("x.rs"), nil, "k stopped the server at point")
wait_for(function() return not t.buffer("lsp servers"):find("ned-test-lsp", 1, true) end, "the list without it")
t.eq(t.lua [[
  local v = ned.view.current()
  return v.buffer:line_col(v:selections()[1].head).line
]], 2, "point stays on the remaining server")

switch "x.rs"
run "lsp.start"
wait_for(function() return t.screen():find("More than one server executable available", 1, true) end, "the choice")
t.type "fake-a"
t.keys "RET"
wait_for(function() return server_of("x.rs") == "fake-a running" end, "the other project's server")
switch "scratch"
run "lsp.stop"
wait_for(function() return t.screen():find("Stop which server", 1, true) end, "the question")
t.keys "RET"
t.settle()
t.eq(server_of("main.rs"), nil, "the oldest server, the default, stopped")
t.eq(server_of("x.rs"), "fake-a running", "the other runs on")
run "lsp.stop_all"
t.settle()
t.eq(server_of("x.rs"), nil, "every server stopped")
wait_for(function() return not t.buffer("lsp servers"):find("running", 1, true) end, "an empty list")

switch "main.rs"
t.lua "ned.lsp.enable(true)"
wait_for(function() return server_of("main.rs") == "fake-b running" end, "the server the lookup picks")
local function start_after_stopping()
  run "lsp.start"
  wait_for(function() return t.screen():find("Shut down fake-b before starting another?", 1, true) end, "the question")
  t.keys "y"
  wait_for(function() return t.screen():find("More than one server executable available", 1, true) end, "the choice")
end
start_after_stopping()
t.keys "C-g"
t.settle()
t.eq(server_of("main.rs"), "fake-b running", "quitting the choice keeps the server")
start_after_stopping()
t.type "fake-a"
t.keys "RET"
wait_for(function() return server_of("main.rs") == "fake-a running" end, "the server started by hand")
local newer = t.file("src/newer.rs", "fn newer() {}\n")
t.open(newer)
wait_for(function() return server_of("newer.rs") ~= nil end, "the server of a buffer visited later")
t.eq(server_of("newer.rs"):match("^%S+"), "fake-a", "the server started by hand comes before the lookup")
t.lua "ned.lsp.enable(false)"
t.settle()
t.eq(server_of("newer.rs"), nil, "lsp.enable off stops it")
