-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Windows privileged file operations use the UAC consent prompt and elevated helper.
-- ext: api, proc

local t = ned.test
t.scheme "ned-adv360"
if t.windows then
  t.eq(t.lua "return ned.opt.files.root_helper", "auto", "the default")
  t.open(t.file("uac/readable.conf", "token = 1\n"))
  t.lua [[
    ned_test_root = nil
    ned.spawn(function()
      local ok, err = pcall(ned.command.run, "file.sudo_edit")
      ned_test_root = ok and "ran" or tostring(err)
    end)
  ]]
  for _ = 1, 500 do
    t.settle()
    if t.lua "return ned_test_root" then
      break
    end
  end
  t.eq(t.lua "return ned_test_root", "ran", "file.sudo_edit through uac")
  t.eq(t.lua "return ned.buffer.current():text()", "token = 1\n", "the file's text, read")
  t.ok((t.lua "return ned.modeline.format()" or ""):find("sudo:", 1, true),
    "the bar shows root's buffer: " .. (t.lua "return ned.modeline.format()" or ""))
  t.lua [[ ned.opt.files.root_helper = "sudo" ]]
  t.type "x"
  t.lua [[
    ned_test_saved = nil
    ned.spawn(function()
      local ok, err = pcall(ned.command.run, "file.save")
      ned_test_saved = ok and "saved" or tostring(err)
    end)
  ]]
  local why = "files.root_helper `sudo` runs a Unix shell as root"
  for _ = 1, 500 do
    t.settle()
    local said = (t.lua "return ned_test_saved" or "") .. "\n" .. (t.echo() or "") .. "\n" .. (t.buffer "Messages" or "")
    if said:find(why, 1, true) then
      print("ui/sudo_uac: uac reads a readable file on Windows; a later sudo is refused at save")
      return
    end
    if t.lua "return ned_test_saved" then
      error("the save through sudo: expected " .. why .. ", got " .. said)
    end
  end
  error("the save through sudo never ended")
end

local secret = t.file("uac/secret.conf", "token = 1\n")
local dir = secret:match("^(.*)/secret%.conf$")
local log = dir .. "/sudo.log"
local sudo = t.file("bin/sudo", table.concat({
  "#!/bin/sh",
  ('echo run >> %q'):format(log),
  '[ "$1" = -A ] || exit 1',
  'for last; do :; done',
  'chmod u+r "$last"; cat -- "$last"; s=$?; chmod 000 "$last"; exit $s',
}, "\n") .. "\n")
t.eq(t.proc.run("chmod", "+x", sudo).code, 0)
t.eq(t.proc.run("chmod", "000", secret).code, 0)
local bin = sudo:match("^(.*)/sudo$")
t.lua(([[ ned.env.set("PATH", %q .. ":/usr/bin:/bin") ]]):format(bin))
t.lua [[ ned.opt.files.root_helper = "uac" ]]
t.eq(t.lua "return ned.opt.files.root_helper", "uac")
t.api.start()

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. (t.buffer "Messages" or ""))
end

local function sudo_edit()
  t.keys "M-x"
  t.type "file.sudo_edit"
  t.keys "RET"
  t.type(secret)
  t.keys "RET"
end

sudo_edit()
wait_for(function()
  return (t.buffer "Messages" or ""):find("root_helper `uac`", 1, true) ~= nil
end, "the uac read's failure")
t.ok(t.buffer "secret.conf" == nil, "nothing was read")
t.ok(t.proc.run("test", "-e", log).code ~= 0, "no sudo ran")

t.lua [[ ned.opt.files.root_helper = "sudo" ]]
sudo_edit()
wait_for(function()
  return t.buffer "secret.conf" == "token = 1\n"
end, "the file read through sudo")
