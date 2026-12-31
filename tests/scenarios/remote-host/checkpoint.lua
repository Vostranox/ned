-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Rejecting ordinary closed files checks metadata in batches on the host.
local t = ned.test
t.scheme "ned-adv360"
if not t.ssh_runs("/ssh:testhost:/repo") then return end
local log = t.file("requests", "")
local ssh = t.file("bin/ssh", ([[#!/bin/sh
while [ $# -gt 0 ]; do
  case $1 in
    -O) exit 0 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
test "$1" = testhost || exit 1
case $2 in *"exec xargs -0 "*) echo batch >> %q ;; esac
exec /bin/sh -c "$2"
]]):format(log))
t.proc.script(ssh)
t.lua(("ned.env.set('PATH', %q .. ':/usr/bin:/bin')"):format(ssh:match("^(.*)/ssh$")))
local dir = t.git.fixture("demo")
local remote = "/ssh:testhost:" .. dir
local function write(text)
  for i = 1, 12 do
    local f = assert(io.open(dir .. "/work" .. i, "wb"))
    f:write(text .. "\n")
    f:close()
  end
end
local function wait(check)
  for _ = 1, 200 do
    t.settle()
    if t.lua("return " .. check) then return end
    t.proc.run("sleep", "0.02")
  end
  error(check .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end
write("before")
local paths = {}
for i = 1, 12 do paths[i] = dir .. "/work" .. i end
t.eq(t.proc.run("chmod", "644", table.unpack(paths)).code, 0)
t.lua(("ned.spawn(function() taken = ned.checkpoint.create { path = %q }.ref end)"):format(remote))
wait("taken")
write("after")
t.lua(("ned.spawn(function() opened = ned.review.open { path = %q }.buffer end)"):format(remote))
wait("opened")
assert(io.open(log, "wb")):close()
t.keys "K y"
wait [[ (function()
    for _, d in ipairs(ned.decor.namespace("review"):get(ned.buffer.current())) do
      if d.kind == "eol" and d.text:find("12 rejected", 1, true) then return true end
    end
  end)() ]]
local f = assert(io.open(log))
local events = f:read("a")
f:close()
local _, batches = events:gsub("batch", "")
-- Two publication checks, plus at most one batch each for permissions and links.
t.ok(batches >= 2 and batches <= 4, batches .. " metadata requests")
t.keys "C-c C-k"
wait("ned.buffer.get(opened) == nil")

-- The renamed draft was outside the checkpoint. Restore must leave it alone.
t.file(dir .. "/.gitignore", "*.draft\n")
t.file(dir .. "/minutes.draft", "personal\n")
t.lua(("ned.spawn(function() saved = ned.checkpoint.create { path = %q }.ref end)"):format(remote))
wait("saved")
assert(os.rename(dir .. "/minutes.draft", dir .. "/minutes.txt"))
t.file(dir .. "/fresh.txt", "new\n")
t.lua(("ned.spawn(function() restored = ned.checkpoint.restore { path = %q }.restored end)"):format(remote))
wait("restored")
local draft = assert(io.open(dir .. "/minutes.txt"))
t.eq(draft:read("a"), "personal\n")
draft:close()
t.eq(t.lua [[ return #restored == 1 and restored[1] ]], "fresh.txt")
