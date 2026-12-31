-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Sending a line during connection waits for the remote shell's quoting rules and can be cancelled.
-- ext: proc, term

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" or not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

local name = [[a\'; touch ran #]]
local bad = t.file("host/" .. name .. "/.keep", ""):match("^(.*)/%.keep$")
local start = t.file("host/.keep", ""):match("^(.*)/%.keep$")
local state = t.file("ssh/state/.keep", ""):match("^(.*)/%.keep$")
local fish = t.file("shells/fish", ([==[#!/bin/sh
IFS= read -r line
printf '%%s\n' "$line" > '%s/fish-line'
sleep 60
]==]):format(state))
local ssh = t.file("bin/ssh", ([==[#!/bin/sh
while [ $# -gt 0 ]; do
  case $1 in
    -o|-J|-p|-l) shift 2 ;;
    -O) exit 0 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
sleep 0.4
SHELL=/bin/sh
if [ "$1" = fishhost ]; then SHELL='%s'; fi
export SHELL
exec /bin/sh -c "$2"
]==]):format(fish))
t.eq(t.proc.run("chmod", "+x", ssh, fish).code, 0)
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("HOME", %q)
]]):format(ssh:match("^(.*)/ssh$"), state))

local function read(path)
  local file = io.open(path, "r")
  if not file then return nil end
  local text = file:read("a")
  file:close()
  return text
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end

local function early(host, shell, call)
  t.lua(([[
    ned.opt.terminal.shell = %q
    said = nil
    T = ned.terminal.open { cwd = %q, name = %q, placement = "hidden" }
    ned.spawn(function()
      local ok, err = pcall(function() %s end)
      said = ok and "ok" or tostring(err)
    end)
  ]]):format(shell, "/ssh:" .. host .. ":" .. start, host, call))
end

local remote = ("%q"):format("/ssh:cdhost:" .. bad)
early("cdhost", "/usr/bin/fish", ("T:cd(%s)"):format(remote))
wait_for(function() return t.lua "return said" end, "the cd")
t.eq(t.lua "return said", "ok")
t.lua(([[ T:send_text(%q) T:send_keys("RET") ]]):format("pwd > '" .. state .. "/cd'"))
wait_for(function() return (read(state .. "/cd") or "") ~= "" end, "the shell's directory")
t.eq(read(state .. "/cd"), bad .. "\n", "the shell went into the folder")

early("runhost", "/usr/bin/fish", ("T:run(%q, { cwd = %q, timeout_ms = 20000 })"):format("pwd > '" .. state .. "/run'", bad))
wait_for(function() return (read(state .. "/run") or "") ~= "" end, "the command's output")
t.eq(read(state .. "/run"), bad .. "\n", "the command ran in the folder")

early("fishhost", "/bin/sh", ("T:cd(%q)"):format("/ssh:fishhost:" .. bad))
wait_for(function() return (read(state .. "/fish-line") or "") ~= "" end, "fish's line")
t.eq(read(state .. "/fish-line"), "cd '" .. bad:gsub("[\\']", "\\%0") .. "'\n", "quoted for fish")

t.lua(([[
  ned.opt.terminal.shell = "/usr/bin/fish"
  said = nil
  ned.command.define("test.early_cd", { doc = "Test.", run = function()
    Q = ned.terminal.open { cwd = %q, name = "quithost", placement = "hidden" }
    ned.spawn(function() said = "waiting" Q:cd(%q) said = "went" end)
    ned.spawn(function() while true do end end)
  end })
  ned.keymap.set("global", "<f6>", "test.early_cd")
]]):format("/ssh:quithost:" .. start, "/ssh:quithost:" .. bad))
local quit = t.interrupt_when_busy(30)
t.keys "<f6>"
t.ok(quit:fired(), "the interrupt key was pressed")
t.eq(t.lua "return said", "waiting", "the interrupt key ended the wait")
t.lua(([[ Q:send_text(%q) Q:send_keys("RET") ]]):format("pwd > '" .. state .. "/quit'"))
wait_for(function() return (read(state .. "/quit") or "") ~= "" end, "the shell after the interrupt")
t.eq(read(state .. "/quit"), start .. "\n", "the interrupted cd was not sent")

for _, dir in ipairs { start, bad, state } do
  t.eq(read(dir .. "/ran"), nil, "a part of the name ran in " .. dir)
end
