-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- A flood of server progress reports must leave time to edit and redraw.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
server.open(("fn alpha() {}\n"):rep(5000))
-- Hold the main flood until the edit is ready and the last burst until after it paints.
local burst, total = 256, 100000
local groups = table.concat({burst, total - 2 * burst, burst}, ",")
server.start({"--progress-flood", groups, "--stderr-flood", "524288",
              "--stall", "textDocument/definition=600000"})
t.eq(server.stats().progress, 0, "no progress before the request")
t.lsp.request("attached", "ned-test/startProgress")
server.wait(function()
  local first = server.stats()
  t.ok(not first.progress_finished, "still flooding before the edit")
  return first.progress == burst
end, "first progress burst")
server.diagnostics(4)
t.record_screens()
-- A normal Lua request waits for the core to go quiet, which can drain the entire flood.
local before = tonumber(t.lsp.request("attached", "ned-test/resumeProgress"))
t.ok(before > burst and before < total - burst, "still flooding before the edit")
server.edit()
local after
server.wait(function()
  after = server.stats()
  t.ok(not after.progress_finished, "flood ended during the edit, started at " .. before)
  t.ok(after.progress <= total - burst, "flood passed the last pause, started at " .. before)
  return after.progress > before and after.progress == total - burst
end, "progress after the first painted edit")
local target = tonumber(t.lsp.request("attached", "ned-test/finishProgress", '{"minimum":' .. total .. '}'))
t.eq(target, total, "flood target")
server.placed()
t.lsp.request("attached", "ned-test/resumeProgress")
local final
server.wait(function()
  final = server.stats()
  return final.progress_finished
end, "the progress flood")
t.ok(after.progress < target, "flood continued past the edit")
t.eq(final.progress, target, "all progress reports sent")
server.check()
