-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Shared fixtures for a real server process and a manual input/watch clock.
local t = ned.test
local server = {}
t.scheme "emacs"
t.resize(144, 28)
t.file(".project", "")

function server.wait(ready, what)
  for _ = 1, 1500 do
    t.advance(20)
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

function server.now()
  return t.ext("lsp", "wall_ms")
end

function server.edit()
  local ms = t.ext("lsp", "edit_ms", "q", "qfn")
  t.ok(ms < 250, "first painted edit took " .. ms .. " ms")
end

function server.fallback()
  t.lua [[
    ned.opt.lsp.request_timeout_ms = 400
    local v = ned.view.current()
    v:set_selections({v.buffer:pos {line=2, col=13}})
  ]]
  local start = server.now()
  t.keys "M-."
  server.wait(function()
    local elapsed = server.now() - start
    t.ok(elapsed < 950, "400 ms deadline exceeded, waited " .. elapsed .. " ms")
    return (t.echo() or ""):find("from the index", 1, true)
  end, "index fallback")
  t.ok(server.now() - start >= 370, "did not wait for the configured deadline")
  t.ok(t.echo():find("test-indexer is busy", 1, true), t.echo())
  t.eq(t.lua "return ned.view.current():selections()[1].head", 3, "the local definition")
end

function server.phase()
  return t.lua "local s = ned.lsp.server(ned.buffer.current()); return s and s.status"
end

function server.command(name)
  t.keys "M-x"
  t.type(name)
  t.keys "RET"
end

function server.open(text)
  local path = t.file("main.rs", text or "fn alpha() {}\nfn main() { alpha(); }\n")
  t.open(path)
  t.settle()
  return "file://" .. (path:find("^/") and "" or "/") .. path
end

local function stalls()
  return t.lua "return ned.perf.report().core.stall_count"
end

local before
function server.start(args, phase)
  local cmd = { t.lsp.server(), "--quiet", "--capability", "definitionProvider=true" }
  for _, arg in ipairs(args) do cmd[#cmd + 1] = arg end
  for i, arg in ipairs(cmd) do cmd[i] = ("%q"):format(arg) end
  before = stalls()
  t.lua(([[ned.lsp.register {name = "test-indexer", modes = {"rust"}, cmd = {%s}}
           ned.lsp.enable(true)]]):format(table.concat(cmd, ", ")))
  server.wait(function() return server.phase() == (phase or "running") end, phase or "running")
end

function server.check()
  local slow = t.lua [[
    local slow = {}
    for _, s in ipairs(ned.perf.report().core.stalls) do
      slow[#slow + 1] = s.what .. " " .. s.took_ms
    end
    return table.concat(slow, ", ")
  ]]
  t.eq(stalls(), before, "no new core stalls: " .. slow)
end

-- The wait message can appear before the RPC leaves the client. Only a sent
-- request gets a cancellation notification. Requires --log-requests.
function server.wait_for_request(baseline, method)
  local count = baseline.requested[method] or 0
  server.wait(function()
    return (server.stats().requested[method] or 0) > count
  end, "server received " .. method)
end

-- The 50 ms redraw budget starts when the 200 ms input gate opens.
function server.cancel_definition(baseline)
  t.lua "ned.view.current():set_selections({0})"
  t.record_screens()
  t.keys "M-."
  t.advance(20)
  local waiting = "Waiting for test-indexer"
  t.ok((t.echo() or ""):find(waiting, 1, true), "named wait and stop key\n" .. t.screen())
  local published = t.publishes()
  server.edit()
  t.ok(t.lua [[return ned.buffer.current():text(0,1) == "q"]], "typing passed the gate")
  t.ok(t.publishes() > published and t.screen():find("qfn", 1, true), "edit redrawn\n" .. t.screen())
  t.ok(t.screen():find(waiting, 1, true), "worker remains visible after backgrounding\n" .. t.screen())
  server.wait_for_request(baseline, "textDocument/definition")
  t.keys "C-g"
  t.advance(20)
  t.ok(not t.screen():find(waiting, 1, true), "quit ended the wait\n" .. t.screen())
  local frame = 0
  for _, screen in ipairs(t.screens()) do
    local active = screen:find(waiting, 1, true)
    if frame == 0 and active then frame = 1
    elseif frame == 1 and active and screen:find("qfn", 1, true) then frame = 2
    elseif frame == 2 and not active then frame = 3 end
  end
  t.eq(frame, 3, "frames show the wait, the typed text while waiting, then cancellation")
  t.keys "C-/"
  t.advance(20)
  t.ok(t.lua [[return ned.buffer.current():text(0,2) == "fn"]], "editing still works after quit")
  server.check()
end

function server.stats()
  t.lua [[
    _G.last_stats = nil
    ned.spawn(function()
      _G.last_stats = ned.lsp.request(ned.buffer.current(), "ned-test/stats", {})
    end)
  ]]
  server.wait(function() return t.lua "return _G.last_stats ~= nil" end, "server statistics")
  return t.lua "return _G.last_stats"
end

function server.diagnostics(copies)
  t.lua(([[
    _G.published = false
    ned.spawn(function()
      local b = ned.buffer.current()
      local uri = "file://" .. (b.path:find("^/") and "" or "/") .. b.path
      for _ = 1, %d do
        ned.lsp.request(b, "ned-test/publish", {
          uri = uri, copies = 5000,
          diagnostics = {{message = "repeated", code = 42, severity = 1,
            range = {start = {line = 0, character = 0}, ["end"] = {line = 0, character = 2}}}}
        })
      end
      _G.published = true
    end)
  ]]):format(copies))
end

function server.placed()
  server.wait(function()
    return t.lua "return _G.published and #ned.lsp.diagnostics.get(ned.buffer.current()) == 5000"
  end, "5000 diagnostics")
end

return server
