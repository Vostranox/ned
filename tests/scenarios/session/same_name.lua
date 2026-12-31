-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Session restore identifies files by path even when their names match.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 300 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local one = t.file("one/main.txt", "ONE\n")
local two = t.file("two/main.txt", "TWO\n")
t.open(one)
t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.lua [[ ned.spawn(function() ned.buffer.get("main.txt"):kill() end) ]]
t.settle()
t.open(two)
t.eq(t.lua "return ned.buffer.current().name", "main.txt", "two/main.txt has the recorded name now")

t.keys "M-x session.restore RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("Restored", 1, true) ~= nil
end, "the restore")
t.expect_echo_match "^%[ned%] Restored 1 tab, 2 buffers$"
t.eq(t.lua "return ned.buffer.current().path", one, "the window shows the recorded file")
local visiting = t.lua [[
  local out = {}
  for _, b in ipairs(ned.buffer.list()) do
    if b.path then out[#out + 1] = b.path end
  end
  table.sort(out)
  return table.concat(out, " ")
]]
t.eq(visiting, one .. " " .. two, "both files are open, the namesake untouched")
