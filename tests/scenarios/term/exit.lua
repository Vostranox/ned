-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Shell exit normally restores the previous buffer. Command terminals keep their output.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("term/exit: this build has no terminal engine")
  return
end
local shell = t.shell("sh> ")
t.lua(("ned.opt.terminal.shell = %q"):format(t.command_line(shell)))
local before = t.lua [[ return ned.buffer.current().name ]]

local function shell(name)
  local buffer = t.lua(([[ return ned.terminal.open { name = %q, placement = "window" }:buffer().name ]]):format(name))
  t.ok(t.term.wait_screen(buffer, "sh>", 10000), "the shell prompts")
  t.eq(t.lua [[ return ned.buffer.current().name ]], buffer, "in the selected window")
  return buffer
end

local function type_line(name, line)
  t.lua(([[
    local term = ned.terminal.of(ned.buffer.get(%q))
    term:send_text(%q)
    term:send_keys("RET")
  ]]):format(name, line))
end

local function goes(name)
  for _ = 1, 500 do
    if t.lua(("return ned.buffer.get(%q) == nil"):format(name)) then
      return true
    end
    t.term.wait_screen(before, "never shown", 20)
  end
  return false
end

local quiet = shell("quiet")
type_line(quiet, "exit")
t.ok(goes(quiet), "the shell's terminal went with it")
t.eq(t.lua [[ return ned.buffer.current().name ]], before, "its window shows what it showed before")
t.eq(t.lua [[ return #ned.terminal.list() ]], 0, "terminal.switch has nothing left to offer")
t.ok(not (t.echo() or ""):find("exited"), "an exit with 0 says nothing")

local failing = shell("\\[buffer.rename]")
type_line(failing, "exit 1")
t.ok(goes(failing), "a failing shell's terminal goes too")
t.expect_echo(failing .. ": exited with code 1")

t.lua [[ ned.opt.terminal.kill_buffer_on_exit = false ]]
local kept = shell("kept")
type_line(kept, "exit 3")
t.ok(t.term.wait_exit(kept, 10000), "the shell ended")
t.ok(t.term.wait_screen(kept, "Process exited with code 3", 10000), "its footer shows under its output")
t.eq(t.lua [[ return ned.buffer.current().name ]], kept, "the option off keeps it")
t.eq(t.lua [[ return ned.terminal.of(ned.buffer.current()):activity().exit ]], 3, "the retained shell's exit")
t.keys "M-x terminal.restart RET"
t.ok(t.term.wait_screen(kept, "sh>", 10000), "the shell restarted")
t.eq(t.lua [[ return ned.terminal.of(ned.buffer.current()):activity().state ]], "idle", "restart clears the previous exit")
t.lua [[ ned.opt.terminal.kill_buffer_on_exit = true ]]

local argv = t.script("echo done-once", "echo done-once")
local command = t.lua(([[
  return ned.terminal.open { cmd = %s, name = "once", placement = "window" }
    :buffer().name
]]):format(t.source(argv)))
t.ok(t.term.wait_exit(command, 10000), "the command ended")
t.settle()
t.ok(t.term.wait_screen(command, "done-once", 10000), "and keeps its output to read")
t.eq(t.lua [[ return ned.terminal.of(ned.buffer.current()):state() ]], "exited")
t.eq(t.lua [[ return ned.terminal.of(ned.buffer.current()):activity().exit ]], 0, "standalone job's actual exit")
t.eq(t.lua [[ return ned.terminal.of(ned.buffer.current()):activity().command ]], table.concat(argv, " "),
     "the result keeps the full launch command")

local bash = t.windows and t.git_bash() or t.optional("bash")
if not bash then return end
local home = t.file("home/.bashrc", [=[
  PS1='restart> '
  if [[ -f original.txt && -n $NED_SHELL_INPUT_FILE ]]; then
    printf 'report=%s\n' "${NED_SHELL_INPUT_FILE##*/}"
  fi
]=]):match("^(.*)/%.bashrc$")
local origin = t.file("work/original.txt", "start here\n")
local work = origin:match("^(.*)/original%.txt$")
local other = t.file("work/changed directory/child.txt", "")
local child = other:match("^(.*)/child%.txt$")
t.file("work/.project", "")
t.file("work/changed directory/.ned/project.toml", '[options]\n"terminal.shell_integration" = false\n')
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(work))
t.open(other)
for _ = 1, 500 do
  t.settle()
  if not t.lua "return ned.opt.terminal.shell_integration" then break end
  t.proc.run("sleep", "0.02")
end
t.eq(t.lua "return ned.opt.terminal.shell_integration", false, "the other project disables integration")
t.open(origin)
t.eq(t.lua "return ned.opt.terminal.shell_integration", true, "the original project enables integration")
t.lua(([[ ned.env.set("HOME", %q)
  ned.opt.terminal.shell = %q
  ned.opt.terminal.kill_buffer_on_exit = false
]]):format(home, t.command_line { bash, "-i" }))
t.keys "M-x terminal.new_here RET"
local integrated = t.lua [[ return ned.buffer.current().name ]]
local function report()
  t.ok(t.term.wait_screen(integrated, "restart>", 10000), "Bash read its rcfile")
  local file = t.term.screen(integrated):match("report=([%x]+)\n")
  t.ok(file, "Bash started in the original directory with its own integration file")
  t.ok(t.lua(([[ for _, job in ipairs(ned.job.list()) do
    if job.pty and job.label == %q then return true end
  end ]]):format(bash .. " -i")), "the selected Bash executable and its -i argument")
  return file
end
local first = report()

type_line(integrated, "cd 'changed directory'")
local function comparable(path)
  if t.windows then return path:gsub("\\", "/"):gsub("^//%?/", ""):lower() end
  return path
end
local expected = comparable(child)
for _ = 1, 500 do
  t.settle()
  if comparable(t.lua "return ned.buffer.current().dir") == expected then break end
  t.proc.run("sleep", "0.02")
end
t.eq(comparable(t.lua "return ned.buffer.current().dir"), expected, "OSC 7 updates the buffer directory")
local function recorded()
  return comparable(t.lua(([[ for _, b in ipairs(ned.session.capture().buffers) do
    if b.name == %q then return b.data.cwd end
  end ]]):format(integrated)))
end
t.eq(recorded(), expected, "the saved session records the directory after cd")
type_line(integrated, "exit")
t.ok(t.term.wait_exit(integrated, 10000), "the integrated shell exited")
t.lua [[ ned.opt.terminal.shell = "zsh" ]]
t.keys "M-x terminal.restart RET"
t.eq(comparable(t.lua "return ned.buffer.current().dir"), comparable(work), "restart restores the buffer directory")
t.eq(recorded(), comparable(work), "the saved session records the restart directory")
t.ok(report() ~= first, "the restarted Bash got a fresh integration file")
