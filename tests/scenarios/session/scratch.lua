-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Restoring a saved scratch buffer preserves text typed since the recording.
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

local function restored(count)
  t.keys "M-x session.restore RET"
  wait_for(function()
    local _, n = (t.buffer("Messages") or ""):gsub("%[ned%] Restored", "")
    return n >= count
  end, "restore " .. count)
end

t.lua [[ ned.opt.session.save_scratch = true ]]
t.keys "M-x session.save RET"
t.expect_echo "Nothing to save (only scratch buffers)"
t.open(t.file("w/a.txt", "alpha\n"))
t.lua [[ ned.window.current():split("right") ]]
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("scratch")) ]]
t.lua [[ ned.buffer.get("scratch"):insert(0, "OLD NOTES\n") ]]
t.keys "M-x session.save RET"
wait_for(function() return t.echo() == "Session saved" end, "the saved session")

t.lua [[ ned.buffer.get("scratch"):insert(0, "PRECIOUS NEW WORK\n") ]]
restored(1)
t.eq(t.buffer("scratch"), "PRECIOUS NEW WORK\nOLD NOTES\n", "the live scratch keeps the new work")
t.eq(t.buffer("scratch<2>"), "OLD NOTES\n", "the saved text comes back beside it")
local shown = t.lua [[
  local out = {}
  for _, w in ipairs(ned.window.list()) do out[#out + 1] = w.buffer.name end
  table.sort(out)
  return table.concat(out, " ")
]]
t.eq(shown, "a.txt scratch<2>", "the window that showed the saved scratch shows it")

t.lua [[ ned.spawn(function() ned.buffer.get("scratch<2>"):kill() end) ]]
t.settle()
t.lua [[
  local b = ned.buffer.get("scratch")
  b:delete(0, #b:text())
  b:insert(0, "SECOND\n")
  local windows = ned.window.list()
  windows[#windows]:set_buffer(b)
]]
t.keys "M-x session.save RET"
wait_for(function() return t.echo() == "Session saved" end, "the replacement session")
t.lua [[ local b = ned.buffer.get("scratch") b:delete(0, #b:text()) ]]
restored(2)
t.eq(t.buffer("scratch"), "SECOND\n", "the empty scratch is filled")
t.eq(t.buffer("scratch<2>"), nil, "and no second scratch is made")

t.lua [[ ned.spawn(function() ned.buffer.get("a.txt"):kill() end) ]]
t.settle()
t.keys "M-x session.save RET"
wait_for(function() return t.echo() == "Session saved" end, "the scratch-only session")
t.lua [[ local b = ned.buffer.get("scratch") b:delete(0, #b:text()) ]]
wait_for(function()
  return t.lua [[
    for _, b in ipairs(ned.session.recorded().buffers) do
      if b.name == "scratch" then return b.data.text == "" end
    end
  ]]
end, "the recording clears the last scratch note")
