-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Lua terminal handles deliver output and events to listeners and wake pending callers on close.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("term/lua_api: this build has no terminal engine")
  return
end
local shell = t.shell("sh> ")
t.lua(([[
  _G.term = ned.terminal.open { cmd = %s, name = "api", placement = "window" }
  _G.exits = {}
  term:on("exit", function(ev) table.insert(exits, ev.args[1]) end)
]]):format(t.source(shell)))
-- cmd ends a command's output with an empty line.
local ended = t.windows and "\n\n" or "\n"
local name = t.lua [[ return term:buffer().name ]]
t.eq(t.lua [[ return #ned.terminal.list() ]], 1)
t.eq(t.lua [[ return ned.terminal.of(term:buffer()) == term ]], true)
t.eq(t.lua [[ return term:state() ]], "char")
t.ok(t.term.wait_screen(name, "sh>", 10000), "the shell prompts")

t.lua [[
  waiting = ned.spawn(function()
    local ok, err = pcall(term.wait_output, term, { text = "never printed", timeout_ms = 60000 })
    wait_error = not ok and err.kind
  end)
]]
t.settle()
t.lua "waiting:cancel()"
t.settle()
t.eq(t.lua "return wait_error", "cancelled")

t.lua [[ ned.spawn(function()
  term:send_text("echo from-lua")
  term:send_keys("RET")
  _G.seen = term:wait_output { regex = "^from-lua$", timeout_ms = 10000 }
  _G.screen = term:read { source = "visible" }
end) ]]
t.ok(t.term.wait_screen(name, "from-lua" .. ended .. "sh>", 10000), "the keys reached the shell")
for _ = 1, 500 do
  if t.lua [[ return seen ]] ~= nil then
    break
  end
  t.term.wait_screen(name, "never shown", 10)
end
t.eq(t.lua [[ return seen ]], true, "wait_output saw it; messages: " .. t.buffer("Messages"))
t.ok(t.lua [[ return screen:find("from-lua", 1, true) ~= nil ]], "read gives the screen")

local count = t.windows and "for /L %i in (1,1,3000) do @echo %i" or "seq 1 3000"
local keys = {}
for key in count:gmatch(".") do
  keys[#keys + 1] = key == " " and "SPC" or key
end
keys[#keys + 1] = "RET"
t.lua(([[ ned.spawn(function()
  term:send_keys(%s)
  _G.long = term:wait_output { regex = "^2999$", source = "all", timeout_ms = 10000 }
  _G.recent = term:read { source = "recent", lines = 3 }
end) ]]):format(t.source(keys)))
for _ = 1, 500 do
  if t.lua [[ return long ]] ~= nil then
    break
  end
  t.term.wait_screen(name, "never shown", 10)
end
t.eq(t.lua [[ return long ]], true, "wait_output reads the history line by line")
t.ok(t.lua [[ return recent:find("3000", 1, true) ~= nil ]], "read takes the recent rows")

t.lua [[ term:set_state("copy") ]]
t.eq(t.lua [[ return term:state() ]], "copy")
t.lua [[ term:set_state("char") ]]
t.lua [[ term:send_keys("e x i t SPC 4 RET") ]]
t.ok(t.term.wait_exit(name, 10000), "the shell ended")
t.settle()
t.eq(t.lua [[ return exits[1] ]], 4, "the exit handler got the code")
t.eq(t.lua [[ return term:state() ]], "exited")

t.lua [[ ned.spawn(function()
  _G.missed = term:wait_output { text = "not printed", timeout_ms = 30000 }
end) ]]
for _ = 1, 100 do
  if t.lua [[ return missed ]] ~= nil then break end
  t.term.wait_screen(name, "never shown", 10)
end
t.eq(t.lua [[ return missed ]], false, "an exited shell finishes the wait at once")

t.lua(([[
  local function open()
    return ned.terminal.open { placement = "hidden", cwd = %q, initial_state = "passthrough" }
  end
  one, two = open(), open()
]]):format(t.tmp()))
t.eq(t.lua [[ return one:state() ]], "passthrough")
local base = t.lua [[ return one:name() ]]
t.ok(base:find("/shell$"), base)
t.eq(t.lua [[ return two:name() ]], base .. "<2>")
t.lua [[ one:rename("one") ]]
t.eq(t.lua [[ return two:name() ]], base .. "<2>")
t.lua [[ one:kill() ]]
t.settle()
t.eq(t.lua [[ return two:name() ]], base .. "<2>")
t.lua [[ two:rename("notes") ]]
t.eq(t.lua [[ return two:rename("") ]], base .. "<2>")

t.lua [[ ned.spawn(function()
  killed_wait = two:wait_output { text = "never printed", timeout_ms = 60000 }
end) ]]
t.settle()
t.eq(t.lua [[ return killed_wait ]], nil)
t.lua [[ two:kill() ]]
t.settle()
t.eq(t.lua [[ return killed_wait ]], false, "killing a terminal ends its output wait")
t.eq(t.lua [[ return select(2, pcall(two.send_text, two, "x")).kind ]], "user")

local shell_once = t.script([[
  printf '\033]133;A\007$ \033]133;B\007true\033]133;C\007\033]133;D;1\007'
  printf '\033]133;A\007once> \033]133;B\007'
  read line
  printf '\033]133;C\007waiting...'
  read line
  printf '\033]133;D;0\007\033]133;A\007again> \033]133;B\007'
  read line
  printf '\033]133;C\007answer\033]133;D;7\007'
]], [[
  $e = [char]27
  $b = [char]7
  [Console]::Write([string]$e + ']133;A' + $b + '$ ' + $e + ']133;B' + $b + 'true' + $e + ']133;C' + $b + $e + ']133;D;1' + $b)
  [Console]::Write([string]$e + ']133;A' + $b + 'once> ' + $e + ']133;B' + $b)
  $null = [Console]::ReadLine()
  [Console]::Write([string]$e + ']133;C' + $b + 'waiting...')
  $null = [Console]::ReadLine()
  [Console]::Write([string]$e + ']133;D;0' + $b + $e + ']133;A' + $b + 'again> ' + $e + ']133;B' + $b)
  $null = [Console]::ReadLine()
  [Console]::Write([string]$e + ']133;C' + $b + 'answer' + $e + ']133;D;7' + $b)
]])
local once = t.lua(([[
  ned.opt.terminal.shell_integration = false
  ned.opt.terminal.shell = %q
  onetime = ned.terminal.open { name = "once", placement = "window" }
  return onetime:buffer().name
]]):format(t.command_line(shell_once)))
t.ok(t.term.wait_screen(once, "once>", 10000), "the shell prompts")
t.lua [[ ned.spawn(function()
  silent = onetime:read { source = "last-output" }
  matched_echo = onetime:wait_output { text = "true", source = "last-output" }
end) ]]
t.settle()
t.eq(t.lua [[ return silent ]], "", "the echo and the next prompt are outside the command's output")
t.lua [[
  running = ned.spawn(function()
    local ok, err = pcall(onetime.run, onetime, "wait")
    run_error = not ok and err.kind
  end)
]]
t.ok(t.term.wait_screen(once, "waiting...", 10000), "the command is running")
t.lua "running:cancel()"
t.settle()
t.eq(t.lua "return run_error", "cancelled")
t.lua [[ onetime:send_keys("RET") ]]
t.ok(t.term.wait_screen(once, "again>", 10000), "the shell is still usable")
t.record_screens()
t.lua [[ ned.spawn(function() reply = onetime:run("go") end) ]]
for _ = 1, 500 do
  t.settle()
  if t.lua [[ return reply ~= nil and matched_echo ~= nil and onetime:state() == nil ]] then break end
  t.term.wait_screen(name, "never shown", 10)
end
t.eq(t.lua [[ return onetime:state() ]], nil, "the shell closed its buffer")
t.eq(t.lua [[ return matched_echo ]], false, "a wait cannot match a silent command's echo")
t.eq(t.lua [[ return reply and reply.exit ]], 7, "the shell's exit cannot replace the command status")
t.eq(t.lua [[ return reply and reply.output ]], "answer", "the output outlives the buffer")
for _, screen in ipairs(t.screens()) do
  t.ok(not screen:find("Not a terminal buffer", 1, true), screen)
end
