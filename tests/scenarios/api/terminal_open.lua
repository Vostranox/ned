-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A client launched in a terminal can open files in its window. A job lacks that permission.
-- ext: api, term

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("api/terminal_open: this build has no terminal engine")
  return
end
local a = t.file("a.txt", "a\n")
local b = t.file("b.txt", "b\n")
local out = t.file("out", "")
local api = t.api.start()
t.ok(api.cli, "the thin client is built beside ned-editor")

-- The shell registers after the fork, once its program runs.
local script = ([[
case "$(command -v ned)" in */bin/*/ned) echo linked ;; *) echo "not linked: $(command -v ned)" ;; esac > '%s'
sleep 0.3
ned '%s'
echo "rc=$?" >> '%s'
exec sleep 60
]]):format(out, b, out)
local ps = ([==[
$ned = (Get-Command ned -ErrorAction SilentlyContinue).Source
$said = if ($ned -match '[\\/]bin[\\/][^\\/]+[\\/]ned(\.exe)?$') { "linked" } else { "not linked: $ned" }
[IO.File]::WriteAllText('%s', "$said`n")
Start-Sleep -Milliseconds 300
& ned '%s'
[IO.File]::AppendAllText('%s', "rc=$LASTEXITCODE`n")
Start-Sleep 60
]==]):format(out, b, out)
local name = t.lua(([[
  return ned.terminal.open { cmd = %s, name = "sh", placement = "window" }:buffer().name
]]):format(t.source(t.script(script, ps))))
t.eq(t.term.wait_bytes(out, "linked\nrc=0\n", 10000), "linked\nrc=0\n", "ned is on the PATH and opens the file")
for _ = 1, 200 do
  if t.lua "return ned.view.current().buffer.name" == "b.txt" then
    break
  end
  t.term.wait_screen(name, "never shown", 10)
end
t.eq(t.lua "return ned.view.current().buffer.name", "b.txt", "in the terminal's window")

local job = t.api.spawn { api.cli, a }
local done = t.api.wait_process(job, 10000)
t.ok(done.code ~= 0, "a job may not open files")
t.ok(
  done.stderr:find("ned: file.open is not allowed for this caller (job)", 1, true),
  "and says so in a line: " .. done.stderr
)
t.eq(t.lua "return ned.buffer.get('a.txt') == nil", true, "a.txt stays closed")
