-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Stopping one of two identical fetches targets the selected process in the repository queue.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local top = t.file("pkill/README", "fixture\n"):match("^(.*)/README$")
local dir = top .. "/repo"
-- The fixture's own configuration names programs, which run only in a trusted project.
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(top))

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return (out.stdout:gsub("\n$", ""))
end

local function settle()
  t.ok(t.git.wait(20000), "the repository and the git buffers settle")
end

local function eventually(check, what)
  for _ = 1, 100 do
    if check() then
      return
    end
    t.git.wait(100)
    t.settle()
  end
  t.ok(check(), type(what) == "function" and what() or what)
end

t.git.git(top, "init", "-q", "-b", "main", "repo")
t.file("pkill/repo/a.txt", "a\n")
git("add", "a.txt")
git("commit", "-q", "-m", "First")
local starts = t.file("pkill/bin/starts", "")
local upload_pack = t.file("pkill/bin/slow-upload-pack", [[
#!/bin/sh
echo started >> "${0%/*}/starts"
# Keep the response pipe open while git waits for its first packet.
while IFS= read -r packet; do :; done
]])
t.eq(t.proc.run("/bin/chmod", "+x", upload_pack).code, 0, "the upload-pack stub runs")
git("remote", "add", "slow", dir)
git("config", "remote.slow.uploadpack", upload_pack)
t.git.open(dir)
-- Start from a file because status refuses a second running command.
t.open(dir .. "/a.txt")
settle()

local function upload_starts()
  local f = assert(io.open(starts))
  local log = f:read("a")
  f:close()
  return log
end

local function remote_command(name)
  t.keys "M-x"
  t.settle()
  t.type(name)
  t.keys "RET"
  t.settle()
  eventually(function()
    return t.lua("return ned.buffer.current().name"):find("^Minibuf") ~= nil
  end, "the remote prompt")
  t.type "slow"
  t.keys "RET"
  t.settle()
  t.advance(1000)
  t.settle()
end
local function fetch() remote_command("git.fetch_elsewhere") end
fetch()
eventually(function() return upload_starts() == "started\n" end, "the first fetch reached upload-pack")
fetch()

local function fetches()
  local text = t.buffer("process: repo") or ""
  local lines = {}
  for line in text:gmatch("[^\n]*") do
    if line:find("fetch", 1, true) and line:find("slow", 1, true) then
      lines[#lines + 1] = line
    end
  end
  return lines
end

t.keys "M-x git.status_dwim RET"
t.settle()
t.keys "$"
t.settle()
eventually(function()
  local lines = fetches()
  return #lines == 2 and lines[1]:match("^%s*run ") and lines[2]:match("^queued ")
end, function()
  return "one running and one queued: " .. table.concat(fetches(), " | ")
end)

local function request_kill(heading)
  t.lua(string.format([[
    local text = ned.buffer.current():text()
    local at = assert(text:find(%q, 1, true))
    ned.view.current():set_selections({ at - 1 })
  ]], heading))
  t.keys "k"
  t.settle()
end

local function kill_entry(state, name)
  name = name or "fetch"
  request_kill(state .. " git " .. name)
  t.ok(t.screen():find("Kill git " .. name, 1, true), "asked about it: " .. t.screen())
  t.keys "y"
  -- git is interrupted, then terminated after 2 s and killed after 5 s, on the editor's clock.
  t.settle()
  t.advance(6000)
  t.settle()
end

kill_entry("queued")
eventually(function()
  local lines = fetches()
  return #lines == 2 and lines[1]:match("^%s*run ") and lines[2]:match("^%s*%? ")
end, "the queued command stopped before the running command")

request_kill(fetches()[2])
t.expect_messages("^That command ended$")
t.eq(t.lua("return ned.buffer.current().name"), "process: repo", "no question about the other fetch")
t.ok(fetches()[1]:match("^%s*run "))

kill_entry("run")
eventually(function()
  local lines = fetches()
  return #lines == 2 and not lines[1]:match("^%s*run ") and not lines[2]:match("^%s*run ")
end, function()
  return "both stopped: " .. table.concat(fetches(), " | ")
end)
for _, line in ipairs(fetches()) do
  t.ok(line:match("^%s*%? "), "no exit code: " .. line)
end
local _, stopped = t.buffer("process: repo"):gsub("\nfetch stopped\n", "")
t.eq(stopped, 2, "both fetches end with their stopped line")
t.eq(upload_starts(), "started\n", "the queued fetch never reached upload-pack")

t.keys "q"
t.settle()
t.open(dir .. "/a.txt")
remote_command("git.checkout_remote_ref")
eventually(function() return upload_starts() == "started\nstarted\n" end, "ls-remote reached upload-pack")
fetch()
t.keys "M-x git.status_dwim RET"
t.settle()
t.keys "$"
t.settle()
eventually(function()
  local log = t.buffer("process: repo") or ""
  return log:find("run git ls-remote", 1, true) and log:find("queued git fetch", 1, true)
end, "the listing blocks the fetch")
t.advance(31000)
eventually(function()
  return t.buffer("process: repo"):find("ls-remote (k stops it)", 1, true)
end, "the listing shows how to stop it")
kill_entry("run", "ls-remote")
eventually(function() return upload_starts() == "started\nstarted\nstarted\n" end, "the fetch starts")
kill_entry("run")
settle()
