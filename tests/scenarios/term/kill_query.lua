-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: term, api

-- Killing a terminal buffer asks while a command runs. Live asks even for an idle shell.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("term/kill_query: this build has no terminal engine")
  return
end
local shell = t.shell("sh> ")
t.lua(("ned.opt.terminal.shell = %q"):format(t.windows and "cmd.exe /D" or t.command_line(shell)))
t.lua [[ ned.opt.terminal.shell_integration = false; ned.opt.side.width = 56 ]]
local function open(name)
  return t.lua(([[ return ned.terminal.open { name = %q }:buffer().name ]]):format(name))
end
local function kill()
  t.lua [[ ned.spawn(function() ned.command.run("buffer.kill_current") end) ]]
  t.settle()
end
local function gone(name)
  return t.lua(("return ned.buffer.get(%q) == nil"):format(name))
end
local function toggle_live()
  t.lua [[ ned.spawn(function() ned.command.run("live.side") end) ]]
  t.settle()
end

local function wait_gone(name, reason)
  for _ = 1, 500 do
    if gone(name) then return end
    t.term.wait_screen(name, "never shown", 10)
  end
  t.ok(gone(name), reason .. ": " .. t.screen())
end

local idle = open "idle"
t.ok(t.term.wait_screen(idle, "sh>", 10000), "the shell prompts")
kill()
wait_gone(idle, "an idle shell goes without a question")

local panel = open "panel-shell"
t.ok(t.term.wait_screen(panel, "sh>", 10000), "the panel shell prompts")
toggle_live()
local function ask_panel()
  t.keys "k"
  t.ok(t.api.wait_screen("Kill terminal " .. panel .. "?", 10000), t.screen())
end
ask_panel()
t.keys "n"
t.settle()
t.ok(not gone(panel), "no keeps the selected shell open")
ask_panel()
t.keys "y"
wait_gone(panel, "yes closes the selected shell")
toggle_live()

local batch = t.lua [[
  keep_kinds = ned.opt.buffers.kill_others_keep
  ned.opt.buffers.kill_others_keep = { "scratch" }
  batch_shell = ned.terminal.open { name = "batch", placement = "hidden" }
  return batch_shell:buffer().name
]]
t.ok(t.term.wait_screen(batch, "sh>", 10000), "the hidden shell prompts")
t.open(t.file("draft.txt", "before"))
t.lua [[ ned.buffer.current():insert(0, "new") ]]
t.open(t.file("current.txt", "current"))
t.keys "M-x buffer.kill_others RET"
t.ok(t.api.wait_screen("Buffer draft.txt modified", 10000), t.screen())
t.lua [[ batch_shell:send_text("echo waiting"); batch_shell:send_keys("RET") ]]
t.keys "y"
t.settle()
t.eq(t.buffer("draft.txt"), nil)
t.ok(not gone(batch), "input after approval keeps the terminal alive")
t.lua [[ batch_shell:kill(); ned.opt.buffers.kill_others_keep = keep_kinds ]]

local function wait_activity(name, line)
  for _ = 1, 200 do
    local command = t.lua [[ return busy_term:activity().command ]] or ""
    local program = command:lower():gsub("^.*[/\\]", ""):gsub("%.exe ", " ")
    if program == line then return end
    t.term.wait_screen(name, "\0never", 25)
    t.advance(100)
  end
  t.eq(t.lua [[ return busy_term:activity().command ]], line)
end

local busy = open "busy"
t.ok(t.term.wait_screen(busy, "sh>", 10000), "the shell prompts")
local job, line = "sleep", "sleep 30"
if t.windows then
  -- Wait for ping's own output so the foreground check sees the live program under cmd.
  t.keys [[p i n g SPC - 4 SPC - n SPC 3 1 SPC 1 2 7 . 0 . 0 . 1 RET]]
  t.ok(t.term.wait_screen(busy, "TTL=", 10000), "ping replied")
  job, line = "ping", "ping -4 -n 31 127.0.0.1"
else
  -- Quotes prevent the echoed command from matching the output marker.
  t.keys [[s h SPC - c SPC ' e c h o SPC r u n " " n i n g ; SPC e x e c SPC s l e e p SPC 3 0 ' RET]]
  t.ok(t.term.wait_screen(busy, "\nrunning", 10000), "the job runs")
  t.term.wait_screen(busy, "never shown", 50)
end
t.lua [[ busy_view = ned.window.current(); busy_term = ned.terminal.of(busy_view.buffer) ]]
wait_activity(busy, line)
t.eq(t.lua [[ return busy_term:activity().state ]], "running", "a quiet foreground job stays busy")
local function wait_kill_question()
  for _ = 1, 500 do
    t.settle()
    if t.screen():lower():find("is running " .. job .. "; kill it?", 1, true) then
      return
    end
    if gone(busy) then
      break
    end
    t.term.wait_screen(busy, "never shown", 20)
  end
  error("a shell running a job should ask: " .. t.screen())
end
toggle_live()
local live = t.lua [[ return ned.window.side("left"):screen_text() ]]
t.ok(live:lower():find(line, 1, true), live)
t.keys "k"
wait_kill_question()
t.lua [[ busy_term:send_text("x") ]]
t.keys "y"
t.settle()
t.expect_echo "The terminal's activity changed. Try closing it again"
t.ok(not gone(busy), "the single Live question cannot approve later input")
toggle_live()
t.lua [[ busy_view:select() ]]
local elapsed = t.lua [[ return busy_term:activity().elapsed_ms ]]
t.term.wait_screen(busy, "\0never", 50)
t.ok(t.lua [[ return busy_term:activity().elapsed_ms ]] > elapsed, "elapsed time advances without output")
kill()
wait_kill_question()
t.lua [[ busy_term:send_text("x") ]]
t.keys "y"
t.settle()
t.ok(not gone(busy), "input after the question keeps the terminal alive")
kill()
wait_kill_question()
busy = t.lua [[ return busy_term:rename("worker") ]]
t.settle()
t.ok(t.screen():lower():find("worker is running " .. job .. "; kill it?", 1, true), t.screen())
t.keys "y"
wait_gone(busy, "and goes on yes")

if t.windows then
  -- Start-Job keeps a PowerShell child alive after the parent has marked a fresh prompt.
  t.lua [[ ned.opt.terminal.shell_integration = true ]]
  local prompt = t.windows_user_shell()
  local worker = open "worker"
  t.ok(t.term.wait_screen(worker, prompt, 60000), "PowerShell prompted")
  t.lua [[
    worker_shell = ned.terminal.of(ned.buffer.current())
    worker_shell:send_text("$j = Start-Job { Start-Sleep 60 }; Write-Output ('worker-' + [string]$j.State)")
    worker_shell:send_keys("RET")
  ]]
  t.ok(t.term.wait_screen(worker, "worker-Running", 30000), t.term.screen(worker))
  for _ = 1, 500 do
    if t.lua [[ return worker_shell:activity().state ]] == "finished" then break end
    t.term.wait_screen(worker, "never shown", 10)
  end
  t.eq(t.lua [[ return worker_shell:activity().state ]], "finished", "PowerShell returned to its prompt")
  kill()
  wait_gone(worker, "a background worker does not trigger a kill question")
else
  for _, prompt in ipairs { "plain> ", [=[\[\e]133;A\a\]marked> \[\e]133;B\a\]]=] } do
    local rc = t.file("startup", "PS1='" .. prompt .. "'\n")
    local name = t.lua(([[
      busy_term = ned.terminal.open { name = "replace", cmd = { "bash", "--rcfile", %q } }
      return busy_term:buffer().name
    ]]):format(rc))
    t.ok(t.term.wait_screen(name, ">", 10000), t.term.screen(name))
    t.eq(t.lua [[ return busy_term:activity().state ]], "idle")
    -- Both execs keep the shell's PID. The second produces no output to trigger a new sample.
    local script = 'stty -echo; echo re""ady; read line; exec sleep 30'
    t.lua(([[ busy_term:send_text(%q); busy_term:send_keys("RET") ]]):format("exec sh -c '" .. script .. "'"))
    t.ok(t.term.wait_screen(name, "\nready", 10000), t.term.screen(name))
    wait_activity(name, "sh -c " .. script)
    t.lua [[ busy_term:send_keys("RET") ]]
    wait_activity(name, "sleep 30")
    kill()
    t.ok(t.api.wait_screen("is running sleep; kill it?", 10000), t.screen())
    t.keys "n"
    t.lua [[ ned.spawn(function() ned.command.run("server.restart") end) ]]
    t.ok(t.api.wait_screen("sleep is running. Stop it and restart?", 10000), t.screen())
    t.keys "n"
    t.ok(not gone(name), "the replacement survived both refusals")
    t.lua [[ busy_term:kill() ]]
  end
end
