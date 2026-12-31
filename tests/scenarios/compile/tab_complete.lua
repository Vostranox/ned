-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Complete programs, variables and file names in a compile command.
-- The shell must read the selected name literally, even with spaces or brackets.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.completion_ui = "popup" ]]
t.file(".project", "")
for _, name in ipairs { "q/r/s/file.txt", "my notes.txt", "my nodes.txt", "item1.txt" } do
  t.file("w/" .. name, "\n")
end
t.file("w/item[1].txt", "literal\n")
local env_dir = t.file("w/env/one.txt", "1\n"):match("^(.*)/[^/]*$")
t.open(t.file("subdir/inner.txt", "x\n"))

-- FileCheck also contains "ech". The program starting with it should win.
local windows = t.lua [[ return ned.os ]] == "windows"
local ext = windows and ".cmd" or ""
local programs = {}
for _, name in ipairs { "echo", "FileCheck" } do
  programs[#programs + 1] = t.file("bin/" .. name .. ext, "#!/bin/sh\n")
end
local not_yet = t.file("bin/echoes.txt", "not a program\n")
t.eq(t.proc.run("chmod", "+x", (table.unpack or unpack)(programs)).code, 0)
local bin = programs[1]:match("^(.*)/[^/]*$")
t.lua(string.format(
  [[ ned.env.set("PATH", %q)
     ned.env.set("NEDTAB_DIR", %q)
     ned.env.set("NEDTAB_ALPHA", "1")
     ned.env.set("NEDTAB_ALPINE", "2") ]],
  bin,
  env_dir
))

local function input()
  return t.lua [[ return ned.buffer.current():text():match("^Compile %b(): (.*)$") ]]
end

local function ask(text)
  t.keys "M-x compile.project RET"
  t.settle()
  t.type(text)
end

local function complete(text)
  ask(text)
  t.keys "TAB"
  t.settle()
end

local function quit()
  for _ = 1, 3 do
    if not t.lua [[ return ned.buffer.current().name:find("^Minibuf") ~= nil ]] then
      return
    end
    t.keys "C-g"
    t.settle()
  end
end

for _, case in ipairs {
  { "ech", "echo" .. ext .. " " },
  { "cat subd", "cat subdir/" },
  { "echo $NEDTAB_AL", "echo $NEDTAB_ALP" },
  { "cat $NEDTAB_DIR/on", "cat $NEDTAB_DIR/one.txt " },
} do
  complete(case[1])
  t.eq(input(), case[2], case[1])
  quit()
end

-- Changing the mode of a file leaves its directory timestamp alone.
if not windows then
  t.eq(t.proc.run("/usr/bin/env", "PATH=/usr/bin:/bin", "chmod", "+x", not_yet).code, 0)
  complete "echoe"
  t.eq(input(), "echoes.txt ", "a file runnable since the last listing")
  quit()
end

t.lua [[ ned.opt.shell.program = "cmd.exe" ]]
complete "type w/my"
t.eq(input(), 'type "w/my no')
t.keys "TAB"
t.settle()
t.eq(input(), 'type "w/my nodes.txt" ')
quit()
t.lua [[ ned.opt.shell.program = "" ]]

t.proc.posix_shell()
complete "cat w/my"
t.eq(input(), "cat w/my\\ no", "the start the names share, escaped")
quit()
complete "cat w/my\\ not"
t.eq(input(), "cat w/my\\ notes.txt ", "the escaped blank stays in the word")
quit()
complete "cat \"w/my not"
t.eq(input(), "cat \"w/my notes.txt\" ", "inside quotes, which close")
quit()

ask "cat w/q"
t.keys "TAB TAB TAB TAB"
t.settle()
t.eq(input(), "cat w/q/r/s/file.txt ", "each TAB completes the text the one before it left")
quit()

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

if not windows then
  t.lua(string.format([[ ned.env.set("PATH", %q) ]], bin .. ":/usr/bin:/bin"))
end
complete "cat w/item["
t.eq(input(), "cat w/item\\[1\\].txt ")
t.eq(t.proc.run("sh", "-c", input()).stdout, "literal\n", "the shell reads the selected file")
quit()

ask "echo ./sub"
t.keys "TAB RET"
local ran
wait_for(function()
  ran = t.buffer("compile: project") or t.buffer("compile") or ""
  return ran:find("\nCompilation finished at ", 1, true) ~= nil
end, "the compilation")
t.ok(ran:find("^'echo %./subdir/' in [^\n]*\n\n%./subdir/\n"), "the completed command ran: " .. ran)
