-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Resuming a picker restores its query. Choosing a result acts on the selected location or process.

local t = ned.test
local windows = t.lua "return ned.os" == "windows"
t.area_keys()

local function mx(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
  t.settle()
end

local function head()
  return t.lua "return ned.view.current():selections()[1].head"
end

local function line_at_point()
  return t.lua [[
    local b, at = ned.buffer.current(), ned.view.current():selections()[1].head
    return b:line(b:line_col(at).line)
  ]]
end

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

local function session(field)
  return t.lua(string.format("local s = ned.picker.session() return s and s.%s or ''", field))
end

t.open(t.file("notes.txt", "* One\ntext\n* Two\nmore\n"))
mx "outline.pick"
t.type "Two"
t.lua [[ ned.buffer.get("notes.txt"):insert(11, "* New\n") ]]
t.keys "RET"
t.eq(head(), 17, "on the heading after one was inserted above it")

mx "outline.pick"
t.type "On"
t.keys "C-g"
mx "picker.resume"
t.ok((t.buffer("Minibuf-1") or ""):find("^Go to heading: "), "the outline picker again:\n" .. t.screen())
t.eq(session "input", "On", "with the input it had")
t.keys "RET"
t.eq(head(), 0, "and it goes where the outline picker goes")

-- The mark follows edits while the picker is open.
t.keys "M-< C-n C-SPC C-SPC M->"
mx "mark.pick"
t.type "text"
t.lua [[ ned.buffer.get("notes.txt"):insert(0, "x\n") ]]
t.keys "RET"
t.eq(head(), 8, "on the mark after a line was inserted")

-- Replacing the whole outline invalidates every old heading.
mx "outline.pick"
t.type "Two"
t.lua [[
  local b = ned.buffer.get("notes.txt")
  b:delete(0, b:len())
  b:insert(0, "start\n* Two again\n")
]]
t.keys "RET"
t.settle()
t.eq(session "input", "Two", "refresh keeps the filter")
t.eq(session "current", "* Two again", "see the replacement before jumping")
t.keys "RET"
t.eq(head(), 6, "on the new heading")

local ext = windows and ".cmd" or ""
local real, link = "realtool" .. ext, "linktool" .. ext
local script = t.windows and "@echo off\r\necho found\r\n" or "#!/bin/sh\necho found\n"
local bin = (t.file("bin/" .. real, script):gsub("[/\\][^/\\]*$", ""))
t.eq(t.proc.run("chmod", "+x", bin .. "/" .. real).code, 0)
t.symlink(real, bin .. "/" .. link)
local path_name = t.windows and "Path" or "PATH"
local ok, err = t.config(([[
  ned.env.set(%q, "")
  ned.opt.env.path_prepend = { %q }
]]):format(path_name, bin))
t.ok(ok, err)
t.ok(t.proc.run(real).stdout:find("found", 1, true), "the job finds the program by name")
local function pattern(text)
  return (text:gsub("%p", "%%%0"))
end
mx "lookup.executable"
t.type "realtool"
t.keys "RET"
t.settle()
t.ok(line_at_point():sub(-#real - 1) == " " .. real and not line_at_point():find("->", 1, true),
  "on the program's row, not the link's: " .. line_at_point())
mx "lookup.executable"
t.type "linktool"
t.keys "RET"
t.settle()
local target = link .. " -> " .. real
t.ok(line_at_point():sub(-#target) == target, "on the link's row: " .. line_at_point())
t.lua [[ ned.opt.env.path_prepend = {}
        ned.env.unset("PATH") ]]

t.lua [[ ned.env.set("NED_TEST_PICKED", "picked value") ]]
mx "lookup.env"
t.type "NED_TEST_PICKED"
t.keys "RET"
t.eq(t.lua "return ned.kill.get()", "picked value", "the value copied")

local function choose_process(command, pid)
  mx(command)
  t.type(windows and (pid .. " picker-pid") or pid)
  wait_for(function()
    return session("current"):match("^%s*" .. pid .. " ") ~= nil
  end, "process " .. pid .. " in " .. command)
end

if windows then
  local powershell = assert(os.getenv("SystemRoot")) .. [[\System32\WindowsPowerShell\v1.0\powershell.exe]]
  local child = t.proc.spawn(powershell, "-NoProfile", "-NonInteractive", "-Command",
    [[Write-Output ('picker-pid=' + $PID + '-ready'); Start-Sleep -Seconds 60]])
  t.ok(t.proc.wait_output(child, "-ready", 10000), "the child reported its Windows PID")
  local pid = assert(t.proc.output(child):match("picker%-pid=(%d+)%-ready"))
  choose_process("process.kill", pid)
  t.ok((t.buffer("Minibuf-1") or ""):find("^End: "), "the polite End prompt")
  t.keys "C-g"
  choose_process("process.kill_hard", pid)
  t.ok((t.buffer("Minibuf-1") or ""):find("^Kill: "), "the hard Kill prompt")
  t.ok(session("current"):lower():find("powershell.exe", 1, true), "the child's image name")
  t.keys "RET"
  t.settle()
  local exit = t.proc.wait_exit(child, 5000)
  t.ok(exit, "the selected child exited")
  t.eq(exit.signal, 9, "the child ended by a hard kill")
else
  local started = t.proc.run("sh", "-c", "sleep 30 >/dev/null 2>&1 & echo $!")
  local pid = started.stdout:match("%d+")
  t.ok(pid, "a process to kill: " .. started.stdout)
  choose_process("process.kill", pid)
  t.keys "RET"
  -- The new parent may not have reaped the process yet.
  wait_for(function()
    return t.proc.run("sh", "-c", "ps -o stat= -p " .. pid .. " | grep -qv Z").code ~= 0
  end, "the process to end")
end
