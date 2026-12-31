-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A profile can read from the terminal before it finishes its banner. Its input belongs to the
-- profile even if startup takes longer than the restore wait.
-- ext: proc, api

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
t.proc.posix_shell()
t.lua [[ ned.opt.terminal.kill_buffer_on_exit = false ]]
t.resize(180, 30)

local work = t.file("work/file", ""):match("^(.*)/file$")
local dir = work
local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error(what .. "\n" .. (t.buffer("Messages") or ""))
end

if t.windows then
  local profile = t.file("profile.ps1", [=[
[Console]::Write("loading profile")
if (Test-Path read-profile) {
  $answer = [Console]::ReadLine()
  [Console]::WriteLine(" finished <$answer>")
} else {
  while (!(Test-Path release)) { Start-Sleep -Milliseconds 20 }
}
[Console]::Write("$([char]27)]133;A$([char]7)ready> $([char]27)]133;B$([char]7)")
$line = [Console]::ReadLine()
[Console]::WriteLine("next line <$line>")
]=])
  local source = ("& ([ScriptBlock]::Create([IO.File]::ReadAllText('%s')))"):format(profile:gsub("'", "''"))
  local shell = { "powershell.exe", "-NoProfile", "-ExecutionPolicy", "Restricted", "-Command", source }
  t.lua(("ned.opt.terminal.shell = %q"):format(t.command_line(shell)))
else
  -- The local shell is cmd. The SSH fixture runs each remote command locally with its own login shell.
  local profile = t.file("host/shell", [=[#!/bin/sh
printf 'loading profile'
if [ -f occupied ]; then
  printf '\033]133;A\007ready> \033]133;B\007already typing'
  IFS= read -r line
  exit
fi
if [ -f read-profile ]; then
  IFS= read -r answer
  printf ' finished <%s>\n' "$answer"
else
  while [ ! -f release ]; do sleep 0.02; done
fi
printf '\033]133;A\007ready> \033]133;B\007'
IFS= read -r line
printf 'next line <%s>\n' "$line"
]=])
  t.proc.script(profile)
  local ssh = t.file("bin/ssh", ([=[#!/bin/sh
for command do :; done
export SHELL=%q
exec /bin/sh -c "$command"
]=]):format(profile))
  t.proc.script(ssh)
  t.lua(("ned.env.set('PATH', %q .. ':' .. ned.env.get('PATH'))"):format(ssh:match("^(.*)/ssh$")))
  t.lua [[ ned.opt.terminal.shell = "cmd" ]]
  dir = "/ssh:testhost:" .. dir
end

local name = t.lua(([[
  return ned.terminal.open {
    name = "profile", cmd = { "sh", "-c", "echo saved-$1", "sh", "$HOME" }, cwd = %q, placement = "window"
  }:buffer().name
]]):format(dir))
t.ok(t.term.wait_exit(name, 20000), "the saved program exited")
t.ok(t.term.screen(name):find("saved-$HOME", 1, true), t.term.screen(name))
t.keys "M-x session.save RET"
wait_for(function() return t.echo() == "Session saved" end, "saving the terminal")

local function restore()
  t.lua(([[ ned.spawn(function() ned.buffer.get(%q):kill() end) ]]):format(name))
  wait_for(function() return t.lua(("return ned.buffer.get(%q) == nil"):format(name)) end, "removing the terminal")
  t.keys "M-x session.restore_snapshot RET"
  t.ok(t.api.wait_screen("Restore snapshot", 10000), t.screen())
  t.keys "RET"
  t.ok(t.term.wait_screen(name, "loading profile", 20000), "the profile wrote a partial banner")
end

if not t.windows then
  t.file("work/occupied", "")
  restore()
  t.ok(t.term.wait_screen(name, "already typing", 5000), "the prompt is no longer empty")
  t.ok(t.api.wait_screen("use terminal.edit_input", 3000), "the failed insertion offers the saved draft immediately")
  t.ok(not t.term.screen(name):find("saved-$1", 1, true), "the draft did not overwrite input")
  t.term.type("RET")
  t.ok(t.term.wait_exit(name, 10000), "the occupied shell exited")
  assert(os.remove(work .. "/occupied"))
end

restore()
t.term.type("RET")
t.file("work/release", "")
t.ok(t.term.wait_screen(name, "next line <>", 10000), "Enter submitted an empty line:\n" .. t.term.screen(name))
t.ok(t.term.wait_exit(name, 10000), "the first shell exited")

local before = #(t.buffer("Messages") or "")
assert(os.remove(work .. "/release"))
restore()
local draft = [[sh -c 'echo saved-$1' sh '$HOME']]
wait_for(function()
  return (t.buffer("Messages") or ""):find("profile: use terminal.edit_input", before + 1, true)
end, "a pending draft while the profile is still loading")
t.ok((t.buffer("Messages") or ""):find("Saved command: " .. draft, 1, true),
  "the editor kept the literal command for the receiving shell")
t.ok(not t.term.screen(name):find(draft, 1, true), "no draft before the prompt")
t.file("work/release", "")
t.ok(t.term.wait_screen(name, draft, 10000), "the late prompt received the draft:\n" .. t.term.screen(name))
t.term.type("SPC x RET")
t.ok(t.term.wait_screen(name, "next line <" .. draft .. " x>", 10000), t.term.screen(name))
t.ok(t.term.wait_exit(name, 10000), "the slow shell exited")

t.file("work/read-profile", "")
restore()
local function answer(text)
  t.lua(([[ local term = ned.terminal.of(ned.buffer.get(%q))
             term:send_text(%q)
             term:send_keys("RET") ]]):format(name, text))
end
answer("continue")
t.ok(t.term.wait_screen(name, "finished <continue>", 10000), "the profile received only the user's input")
t.ok(t.term.wait_screen(name, "ready>", 10000), "the delayed prompt appeared")
answer("manual")
t.ok(t.term.wait_screen(name, "next line <manual>", 10000), "the late prompt received only the user's input")
