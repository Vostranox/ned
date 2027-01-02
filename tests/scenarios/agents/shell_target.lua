-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: term

-- An implicit send avoids shells running agents. Explicit sends and reads still use them.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("agents/shell_target: this build has no terminal engine")
  return
end
t.file("work/.project", "")
local source = t.file("work/source.txt", "echo sent-line\n")
t.open(source)
local dir = source:match "^(.*)/source%.txt$"
-- An interactive cmd gets prompt marks from ned. /K would run a command and skip integration.
local prompt = t.windows and "dev> " or "\27]133;A\7dev> \27]133;B\7"
local argv = t.shell(prompt)
t.lua(("ned.opt.terminal.shell = %q"):format(t.windows and "cmd.exe /D" or t.command_line(argv)))

local function shell(name, ps1)
  t.shell(ps1 or prompt)
  t.lua(([[
    %s = ned.terminal.open { name = %q, cwd = %q, placement = "hidden" }
  ]]):format(name, name, dir))
  local buffer = t.lua(("return %s:buffer().name"):format(name))
  t.ok(t.term.wait_screen(buffer, ps1 or "dev>", 20000), name .. ": its prompt")
  t.shell(prompt)
  return buffer
end

local function reach(source, what)
  for _ = 1, 400 do
    if t.lua("return " .. source) then
      return
    end
    t.advance(250)
    t.term.wait_screen("none", "never shown", 20)
  end
  t.ok(false, what .. ": " .. t.screen())
end

local function send()
  t.open(source)
  -- An agent's "finished" notice can replace the echo before we see the send result.
  local before = #t.buffer("Messages")
  t.keys "M-x terminal.send_region RET"
  for _ = 1, 500 do
    t.settle()
    for line in t.buffer("Messages"):sub(before + 1):gmatch("[^\n]+") do
      if line:find("^Sent 1 line to ") or line:find("^Terminal .+ is busy ") then
        return line
      end
    end
    t.term.wait_screen("none", "never shown", 20)
  end
  error("the send did not end: " .. t.buffer("Messages"):sub(before + 1))
end

local function terminals()
  return t.lua [[ return #ned.terminal.list() ]]
end

local busy = shell "busy"
t.lua(([[ busy:send_text(%q); busy:send_keys("RET") ]])
  :format(t.command_line(t.stand_in(t.root() .. "/tests/data/agents/claude"))))
t.ok(t.term.wait_screen(busy, "? for shortcuts", 20000), "the agent runs: " .. (t.term.screen(busy) or ""))
reach("#ned.agents.list() == 1", "the agent is detected")

t.open(t.file("work/notes.txt", ""))
t.keys "M-x terminal.insert_screen RET"
for _ = 1, 500 do
  t.settle()
  if t.buffer("notes.txt") ~= "" then
    break
  end
  t.term.wait_screen("none", "never shown", 20)
end
t.ok(t.buffer("notes.txt"):find("? for shortcuts", 1, true), "the agent's screen: " .. t.buffer("notes.txt"))
t.eq(terminals(), 1, "no terminal started")
t.keys "M-x terminal.dir RET"
t.ok(t.api.wait_screen("source.txt", 10000), "its directory is listed: " .. t.screen())
t.eq(t.lua [[ return ned.terminal.target() == busy ]], true)

t.lua [[ ned.opt.terminal.default_target = "busy" ]]
t.ok(send():find("is busy", 1, true), "a named target refuses while the agent runs: " .. (t.echo() or ""))
t.eq(terminals(), 1, "and no other shell starts")
t.lua [[ ned.opt.terminal.default_target = "" ]]

local recorded = t.file("work/recorded", "")
local program = t.lua(([[
  recorder = ned.terminal.open { cmd = %s, name = "recorder", cwd = %q, placement = "hidden" }
  return recorder:buffer().name
]]):format(t.source(t.recorder(recorded)), dir))
t.ok(t.term.wait_screen(program, "ready", 20000), "the recorder runs")
send()
t.eq(terminals(), 3, "a new shell: " .. (t.echo() or ""))
local new = t.lua [[ return ned.terminal.list()[3]:buffer().name ]]
t.lua [[ recorder:send_text("end") ]]
t.eq(t.term.wait_bytes(recorded, "end", 10000), "end", "the recorder got nothing else")
t.lua [[ recorder:kill() ]]
reach("#ned.terminal.list() == 2", "the recorder ended")
-- cmd echoes the command and leaves a blank row after its output.
t.ok(t.term.wait_screen(new, t.windows and "\nsent-line" or "sent-line\ndev>", 10000), t.term.screen(new) or "")

t.lua(([[
  busy:send_text("hello")
  busy:send_keys("RET")
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == %q then w:close() end
  end
]]):format(new))
t.ok(t.term.wait_screen(busy, "Done: hello", 20000), t.term.screen(busy) or "")
t.ok(send():find(new, 1, true), "the free shell took the line: " .. (t.echo() or ""))
t.eq(terminals(), 2)
t.ok(not (t.term.screen(busy) or ""):find("sent-line", 1, true), "the agent got nothing")

t.lua(([[
  local free = ned.terminal.of(ned.buffer.get(%q))
  free:send_text("exit")
  free:send_keys("RET")
]]):format(new))
reach("#ned.terminal.list() == 1", "the free shell ended")

if not t.windows then
  local function record(name, buffer)
    local file = t.file("work/" .. name .. ".rec", "")
    t.lua(([[ %s:send_text(%q); %s:send_keys("RET") ]])
      :format(name, "exec " .. t.command_line(t.recorder(file)), name))
    t.ok(t.term.wait_screen(buffer, "\nready", 20000), name .. ": the recorder runs")
    return file
  end
  local function select_busy(name)
    t.lua(([[ busy:send_text(%q); busy:send_keys("RET") ]]):format(name))
    t.ok(t.term.wait_screen(busy, "Done: " .. name, 20000), t.term.screen(busy) or "")
  end
  local function got_nothing(name, file)
    t.lua(([[ %s:send_text("end") ]]):format(name))
    t.eq(t.term.wait_bytes(file, "end", 10000), "end", name .. " got nothing else")
  end

  local plain = shell("plain", "plain>")
  t.ok(send():find("busy is busy", 1, true), "refused beside an unmarked shell: " .. (t.echo() or ""))
  t.eq(terminals(), 2, "and none starts")
  t.ok(not (t.term.screen(plain) or ""):find("sent-line", 1, true), "the unmarked shell got nothing")

  local file = record("plain", plain)
  t.eq(t.lua [[ return ned.terminal.target() == plain ]], true, "the replaced shell is first")
  t.ok(send():find("is busy", 1, true), "an automatic send refuses the replacement: " .. (t.echo() or ""))
  select_busy("plain")
  t.ok(send():find("^Sent 1 line"), t.echo() or "")
  t.eq(terminals(), 3, "a new shell beside the program")
  got_nothing("plain", file)
  t.lua [[ ned.terminal.list()[3]:kill(); plain:kill() ]]
  reach("#ned.terminal.list() == 1", "both ended")

  -- Without an output marker the shell can appear idle during a command.
  local marked = shell "marked"
  file = record("marked", marked)
  select_busy("marked")
  t.ok(send():find("busy is busy", 1, true), "refused beside it: " .. (t.echo() or ""))
  t.eq(terminals(), 2, "and none starts")
  got_nothing("marked", file)
  t.lua [[ ned.opt.terminal.default_target = "marked" ]]
  t.ok(send():find("^Sent 1 line"), "a named target takes the line: " .. (t.echo() or ""))
  t.lua [[ ned.opt.terminal.default_target = ""; marked:kill() ]]
  reach("#ned.terminal.list() == 1", "it ended")
end

t.lua [[ busy:send_text("exit"); busy:send_keys("RET") ]]
reach("#ned.agents.list() == 0", "the agent ended")
send()
t.eq(terminals(), 1, "no other shell starts: " .. (t.echo() or ""))
t.ok(t.term.wait_screen(busy, "sent-line", 10000), "the shell is free again: " .. (t.term.screen(busy) or ""))
