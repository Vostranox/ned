-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A failed directory listing reports the error and leaves the file prompt usable.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
if t.lua [[ return ned.os ]] == "windows" or t.proc.run("id", "-u").stdout:match("^0") then
  print("prompts/listing_failed: needs a directory this user cannot list")
  return
end
t.resize(100, 30)

local alpha = t.file("listing/alpha.txt", "alpha\n")
local dir = alpha:match("^(.*)/alpha%.txt$")
t.file("listing/beta.txt", "beta\n")
t.file("listing/locked/inside.txt", "inside\n")
t.eq(t.proc.run("chmod", "000", dir .. "/locked").code, 0)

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

local function shows(text)
  return t.screen():gsub("\n", ""):find(text, 1, true) ~= nil
end

local function input()
  return t.lua "return ned.picker.session().input"
end

local ok, err = pcall(function()
  for _, layout in ipairs({ "list", "inline" }) do
    t.lua(([[ ned.opt.prompt.layout = %q ]]):format(layout))
    t.keys "C-x C-f"
    t.type(dir .. "/be")
    wait_for(function()
      return shows "beta.txt"
    end, layout .. ": the folder's file")
    t.keys "C-b C-b"
    t.type "locked/"
    wait_for(function()
      return shows "error:" and shows "Permission denied"
    end, layout .. ": why the folder does not list")
    t.ok(shows "beta.txt", layout .. ": the rows before stay\n" .. t.screen())
    local typed = input()
    t.keys "M-w"
    t.eq(t.lua "return ned.kill.get(0)", typed, layout .. ": copy the input without the old row")
    t.keys "TAB"
    t.eq(input(), typed, layout .. ": TAB completes no row of another folder")
    t.ok(shows "Permission denied", layout .. ": TAB says why\n" .. t.screen())
    for _ = 1, #"locked/" do
      t.keys "DEL"
    end
    wait_for(function()
      return not shows "error:"
    end, layout .. ": the error gone with a listing that answers")
    t.ok(shows "beta.txt", layout .. ": the folder's file again\n" .. t.screen())
    t.keys "C-g"
  end
end)
t.proc.run("chmod", "755", dir .. "/locked")
if not ok then
  error(err, 0)
end
