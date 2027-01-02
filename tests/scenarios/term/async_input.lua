-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2027 Vostranox
-- ext: term, proc

-- Answer a program without leaving its output or giving up terminal navigation.

local t = ned.test
if t.windows or t.term.engine() ~= "ghostty" then return end
t.scheme "ned-adv360"
t.lua [[ ned.opt.shell.program = "/bin/sh" ]]
t.file("project/.project", "")
t.file("project/ask.sh", [[
  printf 'Welcome\nName: '
  IFS= read -r name
  stty -echo
  printf 'Hello %s\n[sudo] password for tester: ' "$name"
  IFS= read -r secret
  stty echo
  printf '\nReceived %s characters\nPreparing\n' "${#secret}"
  while [ ! -f ready ]; do sleep 0.02; done
  stty -echo
  printf 'Unlock: '
  IFS= read -r answer
  stty echo
  printf '\nUnlocked with %s characters\nConfirm: ' "${#answer}"
  IFS= read -r answer
  printf 'Done %s\n' "$answer"
]])
local file = t.file("project/sub/file.txt", "")

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error(("Waiting for %s\n%s\n%s"):format(what, t.screen(), t.echo() or ""))
end

local function run(command, line)
  t.open(file)
  t.keys("M-x " .. command .. " RET")
  wait_for(function() return t.lua [[ return ned.buffer.current():text():find("^Async shell") ~= nil ]] end,
    "the shell command prompt")
  t.type(line)
  t.keys "RET"
  wait_for(function() return t.lua [[ return ned.mode.current() == "shell-output" ]] end, "the output popup")
  t.eq(t.lua [[ return ned.modal.current() ]], "copy")
  t.eq(t.lua [[ return ned.keymap.lookup("C-c C-s").cmd ]], "shell.send_input")
  return t.lua [[ return ned.buffer.current().name ]]
end

local name = run("shell.async_project", "sh ask.sh")
t.ok(t.term.wait_screen(name, "Name:", 10000), t.screen())
t.keys "C-c C-s"
t.type "discard"
t.eq(t.buffer("Minibuf-1"), "Send input: discard")
t.keys "C-g"
t.eq(t.lua [[ return ned.modal.current() ]], "copy")

t.keys "C-c C-s"
t.type "Ada Lovelace"
t.keys "RET"
t.ok(t.term.wait_screen(name, "Hello Ada Lovelace\n[sudo] password for tester:", 10000),
  "only the submitted line arrived")
t.eq(t.lua [[ return ned.modal.current() ]], "copy")

-- The program's cursor still identifies its password question after moving point.
t.keys "<up> C-c C-s"
t.type "apricot"
t.eq(t.buffer("Minibuf-1"), "Password: *******")
t.keys "RET"
t.ok(t.term.wait_screen(name, "Received 7 characters\nPreparing", 10000), "the program received the answer")
t.ok(not t.term.screen(name):find("apricot", 1, true), "no password echo")

-- The program can turn off echo after the editor opens the input prompt.
t.keys "C-c C-s"
t.type "pear"
t.eq(t.buffer("Minibuf-1"), "Send input: pear")
t.file("project/ready", "")
t.ok(t.term.wait_screen(name, "Unlock:", 10000))
wait_for(function() return t.buffer("Minibuf-1") == "Password: ****" end, "the draft to become masked")
t.keys "RET"
t.ok(t.term.wait_screen(name, "Unlocked with 4 characters\nConfirm:", 10000))
t.ok(not t.term.screen(name):find("pear", 1, true), "the delayed answer was hidden")
t.eq(t.lua [[ return table.concat(ned.history.get("shell-input"), "|") ]], "Ada Lovelace")

t.keys "C-g"
t.eq(t.lua [[ return ned.modal.current() ]], "char", "the terminal can also take direct input")
t.term.type "y RET"
t.ok(t.term.wait_screen(name, "Done y", 10000), "the program read the final answer")
t.ok(t.term.wait_exit(name, 10000))
t.keys "C-c C-s"
t.ok((t.echo() or ""):find("has exited", 1, true), "an exited command takes no input")
t.keys "q"

t.scheme "emacs"
t.file("project/sub/colour.sh", [[
  printf 'Colour: '
  IFS= read -r colour
  printf 'result-%s\nPassphrase: ' "$colour"
  IFS= read -r phrase
  printf '\nRead %s characters\n' "${#phrase}"
  while [ ! -f stop ]; do sleep 0.02; done
]])
name = run("shell.async_here", "sh colour.sh")
t.ok(t.term.wait_screen(name, "Colour:", 10000))
t.keys "C-c C-s"
t.type "blue"
t.keys "RET"
t.ok(t.term.wait_screen(name, "result-blue\nPassphrase:", 10000), "the same shortcut works in the local directory")

-- The label alone also masks a password when the program leaves echo enabled.
t.keys "C-c C-s"
t.type "plum"
t.eq(t.buffer("Minibuf-1"), "Password: ****")
t.keys "RET"
t.ok(t.term.wait_screen(name, "Read 4 characters", 10000))
t.ok(not t.term.screen(name):find("plum", 1, true), "the answer was written without echo")

t.keys "C-c C-s"
t.type "late"
t.file("project/sub/stop", "")
t.ok(t.term.wait_exit(name, 10000))
t.keys "RET"
t.ok((t.echo() or ""):find("has exited", 1, true), "the program exited while the prompt was open")
