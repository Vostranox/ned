-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Opening a link to another machine asks before connecting, regardless of how the address is spelled.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

t.resize(220, 30)
local file = t.file("host/srv/alpha.txt", "alpha\n")
local log = t.file("ssh/runs.log", "")
local ssh = t.file("bin/ssh", [==[#!/bin/sh
echo run >> "${FAKE_SSH_LOG:?}"
for line do :; done
exec /bin/sh -c "$line"
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("FAKE_SSH_LOG", %q)
]]):format(ssh:match("^(.*)/ssh$"), log))

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

local function runs()
  return t.proc.run("cat", log).stdout
end

local function asks(what)
  wait_for(function()
    return t.screen():find("which may be on another machine?", 1, true) ~= nil
  end, "the question about " .. what)
  t.eq(runs(), "", what .. ": nothing connected")
end

local function follow(address)
  t.keys "M-x markdown.open_link RET"
  t.type(address)
  t.keys "RET"
  asks(address)
end

local host = "/ssh:testhost:" .. file
for _, address in ipairs {
  host,
  "/." .. host,
  "/" .. host,
  "/.//" .. host,
  "file://" .. host,
  "file:///." .. host,
} do
  follow(address)
  t.keys "n"
  t.settle()
  t.expect_echo "Not opened"
end

t.open(t.file("links.txt", "file:///." .. host .. "\n"))
t.lua [[ ned.view.current():set_selections({ 8 }) ]]
t.keys "C-."
t.settle()
t.keys "RET"
asks "a URL at point"
t.keys "n"
t.settle()
t.eq(runs(), "", "no answer but `y` connects")

follow(host)
t.keys "y"
wait_for(function()
  return t.buffer "alpha.txt" == "alpha\n"
end, "the host's file")
t.ok(runs() ~= "", "the host was asked for it")
