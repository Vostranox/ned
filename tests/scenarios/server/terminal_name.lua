-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A terminal's program can change its title without replacing the name given to ned.
-- ext: api, term

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("server/terminal_name: this build has no terminal engine")
  return
end
local server = t.api.start()
local cmd = t.script([[
  echo ready
  read line
  printf '\033]2;building\007'
  read line
]], [[
  [Console]::WriteLine("ready")
  $null = [Console]::ReadLine()
  [Console]::Title = "building"
  $null = [Console]::ReadLine()
]])
local argv = { server.cli, "-c", "--name", "quake", "--terminal", "--", (table.unpack or unpack)(cmd) }
local run = t.api.wait_process(t.api.spawn(argv, { as = "terminal" }), 20000)
t.eq(run.code, 0, run.stderr)
t.eq(t.lua [[ return ned.window.current().buffer.name ]], "quake")
t.eq(t.lua [[ return ned.terminal.list()[1]:name() ]], "quake")
t.ok(t.term.wait_screen("quake", "ready", 10000), "the program is waiting")
t.lua [[
  local term = ned.terminal.list()[1]
  term:on("title", function(ev)
    if ev.args[1] == "building" then
      name_after_title = term:name()
      term:send_keys("RET")
    end
  end)
  term:send_keys("RET")
]]
t.ok(t.term.wait_exit("quake", 10000), "the program finished after its title change")
t.eq(t.lua [[ return name_after_title ]], "quake")
t.keys "M-x terminal.restart RET"
t.settle()
t.ok(t.lua [[ return ned.terminal.list()[1]:state() ~= "exited" ]], "the program restarted")
t.ok(t.term.wait_screen("quake", "ready", 10000), "the restarted terminal kept its name")

local me = t.api.client { class = "user" }
t.eq(t.api.try(me, "frame.new", { name = "quake" }).error.kind, "invalid_argument")
t.eq(t.api.try(me, "frame.new", { terminal = cmd, name = "" }).error.kind, "invalid_argument")
t.api.call(me, "frame.new", { terminal = cmd, name = "quake" })
t.eq(t.lua [[ return ned.terminal.list()[2]:name() ]], "quake<2>")
