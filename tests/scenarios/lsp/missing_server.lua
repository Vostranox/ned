-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A missing server is reported once per language and host. The fake SSH host holds its
-- executable lookup so the spinner, slow-lookup echo and stop command can be checked.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 30)

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. "\n" .. (t.buffer "Messages" or ""))
end

local function messages()
  return t.buffer "Messages" or ""
end

local function count(text, what)
  return select(2, text:gsub(what:gsub("%p", "%%%0"), ""))
end

local local_text = "[lsp] No language server for c on this machine: ned-no-such-server is not on PATH"
local mark = "\u{ea86}"

t.file(".project", "")
local a = t.file("a.c", "int a;\n")
t.file("b.c", "int b;\n")
local c = t.file("c.c", "int c;\n")
local d = t.file("host/p/d.c", "int d;\n")
local dir = d:match("^(.*)/d%.c$")
t.file("host/p/.project", "")
t.lua [[ ned.lsp.register { name = "nosuch", modes = { "c" }, cmd = { "ned-no-such-server" } } ]]

t.open "a.c"
t.settle()
t.ok(not messages():find("No language server", 1, true), "quiet with lsp.enable off\n" .. messages())

t.lua [[ ned.lsp.enable(true) ]]
wait_for(function()
  return messages():find(local_text, 1, true) ~= nil
end, "the missing server said")
t.ok(t.screen():find(local_text, 1, true), "in the echo area\n" .. t.screen())
t.ok(t.screen():find(mark, 1, true), "the bar's mark\n" .. t.screen())
t.open "b.c"
t.settle()
t.lua [[ ned.spawn(function() ned.command.run("lsp.list") end) ]]
wait_for(function()
  return (t.buffer "lsp servers" or ""):find("not installed", 1, true) ~= nil
end, "the list's line")
local list = t.buffer "lsp servers"
t.ok(list:find("ned%-no%-such%-server%s+2%s+not installed%s+on this machine"), "two buffers lack it\n" .. list)
t.eq(count(messages(), local_text), 1, "said once for the language and place")

t.open(a)
t.lua [[ ned.mode.set("text") ]]
t.settle()
t.ok(not t.screen():find(mark, 1, true), "no mark in text mode\n" .. t.screen())
t.lua [[ ned.spawn(function() ned.command.run("lsp.list") end) ]]
wait_for(function()
  return (t.buffer "lsp servers" or ""):find("ned%-no%-such%-server%s+1%s+not installed") ~= nil
end, "the list without a.c\n" .. (t.buffer "lsp servers" or ""))

local function check_disabled(reports)
  t.lua [[ ned.lsp.enable(false) ]]
  t.open(c)
  t.settle()
  t.ok(not t.screen():find(mark, 1, true), "no mark with lsp.enable off\n" .. t.screen())
  t.eq(count(messages(), "No language server"), reports, "nothing more said with lsp.enable off")
end

if not t.ssh_runs("/ssh:testhost:/p/d.c") then
  check_disabled(1)
  return
end

local release = dir .. "/allow-probe"
local ssh = t.file("bin/ssh", ([==[#!/bin/sh
while [ $# -gt 0 ]; do
  case $1 in
    -O) exit 0 ;;
    -o|-J|-p|-l) shift 2 ;;
    --) shift; break ;;
    -*) shift ;;
    *) break ;;
  esac
done
shift
case $1 in
  *ned-no-such-server*) while [ -d %q ] && [ ! -f %q ]; do sleep 0.02; done ;;
esac
exec env SHELL=/bin/sh /bin/sh -c "$1"
]==]):format(dir, release))
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
t.lua(([[ ned.env.set("PATH", %q .. ":/usr/bin:/bin") ]]):format(ssh:match("^(.*)/ssh$")))
t.open("/ssh:testhost:" .. dir .. "/d.c")
local looking = "Looking for a language server"
local function lookup_frame()
  local bar = t.lua "return ned.modeline.format()"
  return bar:match(mark .. " (\226[\160-\163].)") or bar:match("lsp (\226[\160-\163].)")
end
wait_for(lookup_frame, "the lookup spinner before the host answers")
t.advance(201)
wait_for(function() return messages():match(looking .. " %([^\n]+ to cancel%)") end, "the slow lookup echo")
local frame = lookup_frame()
t.advance(120)
t.ok(lookup_frame() ~= frame and lookup_frame() ~= nil, "the lookup spinner turns")
t.keys "M-x"
t.type "lsp.stop"
t.keys "RET"
wait_for(function() return not lookup_frame() end, "stop during executable lookup")
t.file("host/p/allow-probe", "")
t.lua [[ ned.spawn(function() ned.command.run("buffer.kill_current") end) ]]
t.settle()
t.open("/ssh:testhost:" .. dir .. "/d.c")
local host_text = "[lsp] No language server for c on testhost: ned-no-such-server is not installed there"
wait_for(function()
  return messages():find(host_text, 1, true) ~= nil
end, "the host's missing server said")

t.eq(lookup_frame(), nil, "the missing server ends the lookup activity")

local fake = t.lsp.server()
local server = t.file("bin/ned-no-such-server", ("#!/bin/sh\nexec %q \"$@\"\n"):format(fake))
t.eq(t.proc.run("chmod", "+x", server).code, 0)
t.lua [[ ned.spawn(function() ned.command.run("buffer.kill_current") end) ]]
t.settle()
t.open("/ssh:testhost:" .. dir .. "/d.c")
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "the host's server running")
t.lua [[ ned.spawn(function() ned.command.run("lsp.list") end) ]]
wait_for(function()
  local list = t.buffer "lsp servers" or ""
  return list:find("ned-no-such-server", 1, true) ~= nil and not list:find("on testhost", 1, true)
end, "the list without the host's line\n" .. (t.buffer "lsp servers" or ""))
t.eq(count(messages(), "No language server"), 2, "nothing said once the server is there")
check_disabled(2)
