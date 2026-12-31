-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Saving project settings defers the trust question until the next use and updates the running server.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
t.proc.posix_shell()

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  what = type(what) == "function" and what() or what
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.buffer("Messages") or "", t.screen()))
end

local function read(path)
  local f = io.open(path)
  if not f then
    return ""
  end
  local s = f:read("a")
  f:close()
  return s
end

local log = t.file("starts.log", "")
local server = t.file("bin/tool-lsp", ([[#!/bin/sh
printf 'level=%%s pid=%%s\n' "$TOOL_LEVEL" $$ >> %q
exec %q --quiet
]]):format(log, t.lsp.server()))
t.proc.script(server)

t.file("tool/.project", "")
local toml = t.file("tool/.ned/project.toml", [==[
name = "tool"

[env]
TOOL_LEVEL = "7"

[[tasks]]
name = "build"
cmd = "echo building"
]==])
local main = t.file("tool/src/main.rs", "fn main() {}\n")
t.lua(([[ ned.lsp.register { name = "fake", modes = { "rust" }, cmd = { %q } }
          ned.lsp.enable(true) ]]):format(server))
t.open(main)
wait_for(function() return t.screen():find("Trust .ned/project.toml of tool? (M-y, M-n, M-v view)", 1, true) end,
  "the first question")
t.keys "M-y"
local function running()
  return t.lua(([[ local s = ned.lsp.server(ned.buffer.get(%q))
                   return s ~= nil and s.status == "running" ]]):format("main.rs"))
end
-- The old and new servers may log in either order. Wait for both startup scripts to finish.
local function alive(pid)
  return t.proc.run("kill", "-0", pid).code == 0
end
local function starts_of(level)
  local with, others = {}, {}
  for got, pid in read(log):gmatch("level=(%d*) pid=(%d+)\n") do
    table.insert(got == level and with or others, pid)
  end
  return with, others
end
-- Git for Windows keeps sh as a stub after exec. Only an unlogged MSYS PID is still starting.
local windows = t.lua "return ned.os" == "windows"
local function slashed(path)
  return (path:gsub("\\", "/"):lower())
end
local function starting()
  if not windows then
    return t.proc.run("pgrep", "-f", server).code == 0
  end
  local logged = {}
  for pid in read(log):gmatch("pid=(%d+)\n") do
    logged[pid] = true
  end
  local ps = t.proc.run("ps")
  assert(ps.code == 0, "Git for Windows' ps lists its processes: " .. ps.stderr)
  for line in ps.stdout:gmatch("[^\r\n]+") do
    local pid, command = line:match("^[%sA-Z]*(%d+)"), line:match("(%S+)%s*$")
    if pid and (command == "/usr/bin/sh" or command == "/usr/bin/bash") and not logged[pid] then
      local args = t.proc.run("cat", "/proc/" .. pid .. "/cmdline").stdout
      if slashed(args):find(slashed(server), 1, true) then
        return true
      end
    end
  end
  return false
end
local function only(level)
  local with, others = starts_of(level)
  if not running() or #with ~= 1 or not alive(with[1]) or starting() then
    return false
  end
  for _, pid in ipairs(others) do
    if alive(pid) then
      return false
    end
  end
  return true
end
wait_for(function() return only("7") end, function()
  return ("one server, the one with the trusted [env] (running: %s, starts: %q)"):format(tostring(running()), read(log))
end)
local starts = read(log)

local function edit_and_save(from, to)
  t.open(toml)
  t.lua(([[
    local b = ned.buffer.current()
    local text = b:text():gsub(%q, %q)
    b:delete(0, b:len())
    b:insert(0, text)
  ]]):format(from, to))
  t.keys "C-x C-s"
  for _ = 1, 25 do
    t.settle()
    t.proc.run("sleep", "0.02")
  end
  t.ok(not t.screen():find("trust?", 1, true) and not t.screen():find("Trust ", 1, true),
    "the save asks nothing\n" .. t.screen())
end

edit_and_save("echo building", "echo rebuilt")
t.ok(running(), "a changed task keeps the server")
t.eq(read(log), starts, "and its [env]: no restart")

edit_and_save('TOOL_LEVEL = "7"', 'TOOL_LEVEL = "8"')
t.ok(running(), "a changed [env] keeps the running server as it was trusted")
t.eq(read(log), starts, "no restart at the save")

t.open(main)
t.keys "M-x"
t.type "project.run_task"
t.keys "RET"
wait_for(function() return t.screen():find("Trust the changed .ned/project.toml of tool? (M-y, n, v view)", 1, true) end,
  "the task picker's question")
t.keys "M-y"
wait_for(function()
  return read(log):sub(1, #starts) == starts and read(log):sub(#starts + 1):match("^level=8 pid=%d+\n$") and only("8")
end, function()
  return ("the restart with the new [env], the old server stopped (starts: %q)"):format(read(log))
end)
t.keys "C-g"
