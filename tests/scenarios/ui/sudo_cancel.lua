-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Cancelling a sudo password prompt aborts the privileged operation.
-- ext: api, proc

local t = ned.test
t.scheme "ned-adv360"
if t.windows then
  t.expect_root_helper_refused "sudo"
  return
end

local secret = t.file("sudo/secret.conf", "token = 1\n")
local dir = secret:match("^(.*)/secret%.conf$")
local log = dir .. "/asked.log"
local hold = dir .. "/hold"
local sudo = t.file("bin/sudo", table.concat({
  "#!/bin/sh",
  '[ "$1" = -A ] || { echo "sudo: a terminal is required" >&2; exit 1; }',
  "shift",
  '[ "$1" = -- ] && shift',
  ('if [ -f %q ]; then'):format(hold),
  '  printf "token = "',
  ('  (while [ -f %q ]; do sleep 0.02; done; echo 1) &'):format(hold),
  '  exit 0',
  'fi',
  ('if [ -f %q ]; then'):format(dir .. "/refuse"),
  '  case "$1" in',
  '    */perl) echo "Sorry, user me is not allowed to execute $1 as root on box." >&2; exit 1 ;;',
  '    cat) chmod u+r "$3"; "$@"; s=$?; chmod 000 "$3"; exit $s ;;',
  '    tee) chmod u+w "$3"; "$@"; s=$?; chmod 000 "$3"; exit $s ;;',
  '  esac',
  'fi',
  "n=0",
  "while [ $n -lt 3 ]; do",
  "  n=$((n+1))",
  ('  echo ask >> %q'):format(log),
  '  pw=$("$SUDO_ASKPASS" "[sudo] password for tester: " </dev/null) || ' ..
    '{ echo "sudo: no password was provided" >&2; exit 1; }',
  '  [ "$pw" = hunter2 ] && break',
  '  echo "Sorry, try again." >&2',
  "done",
  '[ "$pw" = hunter2 ] || { echo "sudo: 3 incorrect password attempts" >&2; exit 1; }',
  'for last; do :; done',
  'chmod u+r "$last"; cat -- "$last"; s=$?; chmod 000 "$last"; exit $s',
}, "\n") .. "\n")
t.eq(t.proc.run("chmod", "+x", sudo).code, 0)
t.eq(t.proc.run("chmod", "000", secret).code, 0)
local bin = sudo:match("^(.*)/sudo$")
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.keymap.set("prompt", "<f9>", "prompt.abort")
  -- The askpass path on every platform (macOS asks in its dialog by default).
  ned.opt.files.root_helper = "sudo"
]]):format(bin))
t.api.start()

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

local function asked()
  return select(2, t.proc.run("cat", log).stdout:gsub("ask\n", ""))
end

local function failures()
  local messages = (t.buffer "Messages" or "") .. "\n"
  local _, cancelled = messages:gsub("\nCancelled\n", "")
  local _, refused = messages:gsub("no password was provided", "")
  return cancelled + refused, cancelled
end

local function sudo_edit()
  t.keys "M-x"
  t.type "file.sudo_edit"
  t.keys "RET"
  t.type(secret)
  t.keys "RET"
end

local function refuse(keys, n)
  sudo_edit()
  t.settle()
  t.ok(t.api.wait_screen("[sudo] password for tester", 20000), keys .. ": asked\n" .. t.screen())
  t.type "abc"
  t.keys(keys)
  wait_for(function()
    return failures() == n
  end, keys .. " failing the read\n" .. (t.buffer "Messages" or ""))
  t.proc.run("sleep", "0.3")
  t.settle()
  t.ok(not t.screen():find("password for", 1, true), keys .. ": no prompt comes back\n" .. t.screen())
  t.eq(asked(), n, keys .. ": asked once")
  local count, cancelled = failures()
  t.eq(count, n, keys .. ": the read failed once")
  t.eq(cancelled, 1, "only the interrupt key stops the helper itself")
  t.ok(t.buffer "secret.conf" == nil, keys .. ": nothing was read")
end

refuse("C-g", 1)
refuse("ESC ESC", 2)
refuse("<f9>", 3)

-- A successful wrapper can leave a child holding the rest of the file.
t.file("sudo/hold", "")
sudo_edit()
wait_for(function()
  return t.buffer "secret.conf" or (t.buffer "Messages" or ""):find("incomplete output", 1, true)
end, "the interrupted output")
assert(os.remove(hold))
t.ok(t.buffer "secret.conf" == nil, "partial output must never become a file buffer")

-- The policy permits cat and tee only. A refusal to run Perl still lets us open the file.
t.file("sudo/refuse", "")
sudo_edit()
wait_for(function()
  return t.buffer "secret.conf" == "token = 1\n"
end, "the file read with cat")
t.eq(asked(), 3, "the fallback did not repeat a password prompt")

t.lua [[ ned.buffer.current():insert(0, "written 1:1\n") ]]
t.keys "C-x C-s"
wait_for(function()
  return (t.buffer "Messages" or ""):find("not allowed to execute", 1, true) ~= nil
end, "the checked writer was refused")
t.eq(asked(), 3, "the save did not try again")
t.eq(t.lua "return ned.buffer.current().modified", true)
t.eq(t.proc.run("chmod", "600", secret).code, 0)
t.eq(t.proc.run("cat", secret).stdout, "token = 1\n")
