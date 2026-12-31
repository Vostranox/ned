-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A preview asks before contacting a new host but loads images beside the remote document.
-- ext: pointer, proc

local t = ned.test
t.area_keys()

local picture = assert(io.open(t.root() .. "/tests/data/images/gradient.png", "rb"))
local bytes = picture:read "a"
picture:close()

local function preview()
  t.lua [[ ned.spawn(function() ned.command.run("markdown.preview") end) ]]
  t.settle()
end

local function window(name)
  return t.lua(([[
    for _, v in ipairs(ned.window.list()) do
      if v.buffer.name == %q then return v:screen_text() end
    end
    return ""
  ]]):format(name))
end

local function gap(name)
  local between = window(name):match "%[image[^\n]*\n(.-)After"
  assert(between, "both lines of " .. name .. ":\n" .. window(name))
  return select(2, between:gsub("\n", ""))
end

-- Windows would send the user's login answer to the server of a share.
local doc = t.file("shares.md", table.concat({
  "![one](%2F%2Fnowhere.invalid/share/a.png)",
  "![two](file:////nowhere.invalid/share/a.png)",
  t.windows and [[![three](\\\\nowhere.invalid\\share\\a.png)]] or "",
  "",
  "After",
  "",
}, "\n"))
t.resize(math.max(160, #doc + 100), 30)
t.open(doc)
t.settle()
preview()
local shares = window "shares.md preview"
local buttons = "[image: one] [image: two]" .. (t.windows and " [image: three]" or "")
t.ok(shares:find(buttons, 1, true), shares)
t.eq(gap "shares.md preview", 1, "no picture of a share")
t.ok(not t.screen():find("Cannot show image", 1, true), "none was tried:\n" .. t.screen())

if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

local far = t.file("host/srv/far.png", bytes)
local dir = far:match "^(.*)/far%.png$"
local state = t.file("ssh/state/.keep", ""):match "^(.*)/%.keep$"
local log = t.file("ssh/runs.log", "")
local ssh = t.file("bin/ssh", [==[#!/bin/sh
ctl=
while [ $# -gt 0 ]; do
  case $1 in
    -o|-J|-p|-l) shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
master=${FAKE_SSH_STATE:?}/${host:?}
if [ -n "$ctl" ]; then rm -f -- "$master"; exit 0; fi
echo "$host" >> "$FAKE_SSH_LOG"
: > "$master"
exec /bin/sh -c "$1"
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("FAKE_SSH_LOG", %q)
  ned.env.set("FAKE_SSH_STATE", %q)
]]):format(ssh:match "^(.*)/ssh$", log, state))

local function runs()
  return #t.proc.run("cat", log).stdout
end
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

local host = "/ssh:testhost:" .. dir
t.file("local.md", ("![far](%s/far.png)\n\nAfter\n"):format(host))
t.open "local.md"
t.settle()
preview()
for _ = 1, 25 do
  t.settle()
  t.proc.run("sleep", "0.02")
end
t.eq(runs(), 0, "no connection to the host the document names")
t.eq(gap "local.md preview", 1, "its picture stays a button")

local row, col = 0
for line in (window "local.md preview" .. "\n"):gmatch "([^\n]*)\n" do
  col = line:find("[image: far]", 1, true)
  if col then break end
  row = row + 1
end
t.ok(col, "the remote picture has a button\n" .. t.screen())
t.click { buffer = "local.md preview", row = row, col = col }
wait_for(function()
  return t.screen():find("which may be on another machine? (y or n)", 1, true) ~= nil
end, "the question a click on it asks")
t.eq(runs(), 0, "no connection before the answer")
t.keys "y"
wait_for(function()
  return t.lua "local b = ned.buffer.get('far.png') return b and b.mode" == "image"
end, "the picture after the answer")
t.ok(runs() > 0, "the click reached the host")

t.file("host/srv/near.md", "![far](far.png)\n\nAfter\n")
t.open(host .. "/near.md")
wait_for(function()
  return t.lua "local b = ned.buffer.get('near.md') return b and b.mode" == "markdown"
end, "the host's document")
preview()
wait_for(function()
  return window("near.md preview"):find("After", 1, true) ~= nil
end, "the preview of the host's document")
t.ok(gap "near.md preview" > 5, "the picture beside it shows:\n" .. window "near.md preview")
t.ok(not t.screen():find("Cannot show image", 1, true), t.screen())
