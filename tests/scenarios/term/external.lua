-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- External terminal commands pass the selected directory and text to the configured program.

local t = ned.test
t.scheme "ned-adv360"
local log = t.file("external.log", "")
local fake = t.file(
  "fake-terminal",
  [[
log=$1; shift
action=$1; shift
{ printf '%s' "$action"; for a in "$@"; do printf ' [%s]' "$a"; done; printf '\n'; } >> "$log"
case $action in
  send) { printf 'stdin<'; cat; printf '>\n'; } >> "$log" ;;
  screen) printf 'the screen\n' ;;
  history) printf 'older\nthe screen\n' ;;
  cwd) printf '%s\n' "$1" ;;
  fail) echo "can't find pane: quake:dev" >&2; exit 1 ;;
esac
]]
)
local fake_ps = t.file(
  "fake-terminal.ps1",
  [==[
$log, $action, $rest = $args
$rest = @($rest | Where-Object { $null -ne $_ })
$line = $action + (($rest | ForEach-Object { " [$_]" }) -join "")
[IO.File]::AppendAllText($log, "$line`n")
switch ($action) {
  "send" { [IO.File]::AppendAllText($log, "stdin<" + [Console]::In.ReadToEnd() + ">`n") }
  "screen" { [Console]::Out.Write("the screen`n") }
  "history" { [Console]::Out.Write("older`nthe screen`n") }
  "cwd" { [Console]::Out.Write("$($rest[0])`n") }
  "fail" { [Console]::Error.Write("can't find pane: quake:dev`n"); exit 1 }
}
]==]
)
local file = t.file("my dir/run.sh", "echo 'hi there'\n")
local dir = file:match "^(.*)/[^/]*$"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "; the echo area: " .. tostring(t.echo()))
end

local function argv(...)
  local words = { "/bin/sh", fake, log, ... }
  if t.windows then
    words = { "powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", fake_ps, log, ... }
  end
  return t.source(words)
end

local function external(actions)
  local fields = {}
  for _, name in ipairs { "send", "cd", "screen", "history", "cwd" } do
    if actions[name] then
      fields[#fields + 1] = name .. " = " .. actions[name]
    end
  end
  t.lua("ned.opt.terminal.external = { " .. table.concat(fields, ", ") .. " }")
end

local function run(name, args)
  t.lua(("ned.spawn(function() ned.command.run(%q, %s) end)"):format(name, args or "nil"))
end

external {
  send = argv "send",
  cd = argv("cd", "cd {dir}"),
  screen = argv "screen",
  history = argv "history",
  cwd = argv("cwd", dir),
}
t.lua [[
  ned.opt.terminal.target = "external"
  ned.keymap.set("global", "<f5>", "terminal.insert_screen")
  ned.keymap.set("global", "<f6>", "terminal.insert_history")
  ned.keymap.set("global", "<f7>", "terminal.send_region")
  ned.keymap.set("global", "<f8>", "terminal.dir")
]]
t.open(file)

t.keys "<f7>"
local sent = ("send\nstdin<cd '%s' && eval 'printf \"\\033[H\\033[22J\\033[2J\"\necho '\\''hi there'\\''\n'>\n"):format(dir)
t.eq(t.term.wait_bytes(log, sent, 10000), sent, "the command line on its standard input")
wait_for(function()
  return t.echo() == "Sent 1 line to external"
end, "the send's message")

run("terminal.cd", ("{ %q }"):format(dir))
local cd = ("cd [cd '%s']\n"):format(dir)
t.eq(t.term.wait_bytes(log, sent .. cd, 10000), sent .. cd, "cd takes the quoted directory")
wait_for(function()
  return t.echo() == ("Terminal directory -> '%s'"):format(dir)
end, "the cd's message")

t.keys "<f5>"
wait_for(function()
  return t.buffer "run.sh" == "the screen\necho 'hi there'\n"
end, "the screen at point")
t.keys "<f6>"
wait_for(function()
  return t.buffer "run.sh" == "the screen\nolder\nthe screen\necho 'hi there'\n"
end, "the history at point")

t.keys "<f8>"
wait_for(function()
  return t.lua "return ned.buffer.current().kind" == "dir"
end, "the listing")
t.eq(t.lua "return ned.buffer.current().dir", dir, "of the terminal's directory")

t.open(file)
t.lua [[ ned.window.current():set_selections({ 0 }) ]]
external { cwd = argv("cwd", "ssh://build/home/me") }
t.keys "<f8>"
wait_for(function()
  return t.echo() == "The terminal's directory is not on this host: ssh://build/home/me"
end, "the remote directory's message")
t.eq(t.lua "return ned.buffer.current().name", "run.sh", "nothing listed")

external { send = argv "fail", screen = '{ "ned-no-such-terminal", "capture" }' }
t.keys "<f7>"
wait_for(function()
  return t.echo() == "terminal.external's send failed: can't find pane: quake:dev"
end, "the failure")
t.keys "<f5>"
wait_for(function()
  return (t.echo() or ""):find("terminal.external's screen: cannot start ned-no-such-terminal", 1, true)
end, "the missing program")
t.keys "<f6>"
wait_for(function()
  return t.echo() == "terminal.external has no history command"
end, "the action left out")
t.eq(t.buffer "run.sh", "the screen\nolder\nthe screen\necho 'hi there'\n", "nothing inserted")

t.lua [[ ned.opt.terminal.target = "ned" ]]
external { screen = argv "screen" }
t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.keys "C-/ <f5>"
t.ok((t.buffer("Minibuf-1") or ""):find("^Terminal: "), "the target is asked: " .. t.screen())
t.type "external"
t.keys "RET"
wait_for(function()
  return t.buffer "run.sh" == "the screen\nthe screen\nolder\nthe screen\necho 'hi there'\n"
end, "the chosen external terminal's screen")

t.keys "<f8>"
wait_for(function()
  return t.echo() == "No terminal runs"
end, "the message")
t.eq(t.lua "return #ned.terminal.list()", 0, "no terminal started")
t.eq(t.lua "return ned.buffer.current().name", "run.sh", "nothing listed")
