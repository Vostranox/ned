-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Saving a write-protected file from hex mode asks first and keeps unsaved bytes on refusal.

local t = ned.test
t.area_keys()
local path = t.file("ro.bin", "abcd")
t.proc.run("chmod", "0444", path)

local function disk()
  local f = assert(io.open(path, "rb"))
  local bytes = f:read("a")
  f:close()
  return bytes
end

local function save()
  t.keys "C-x C-s"
  t.settle()
end

local question = "File ro.bin is write-protected; try to save anyway? (y or n)"

t.lua(([[ ned.spawn(function() ned.command.run("hex.find_file", { %q }) end) ]]):format(path))
t.settle()
t.type "7"
save()
t.ok(t.screen():find(question, 1, true), "the save asks first:\n" .. t.screen())
t.keys "n"
t.settle()
t.expect_messages "Attempt to save to a file that you aren't allowed to write"
t.eq(disk(), "abcd", "a no leaves the file")
t.eq(t.lua "return ned.buffer.current().modified", true, "and the bytes unsaved")

save()
t.keys "y"
t.settle()
t.eq(disk(), "qbcd", "a yes saves")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.eq(t.stat(path).mode, "444", "the file keeps its mode")

-- A rewrite can leave the file id, length, permissions and modification time unchanged.
path = t.file("race.bin", "abcd")
t.touch(path, 1577966400)
t.proc.run("chmod", "0444", path)
t.lua(([[ ned.spawn(function() ned.command.run("hex.find_file", { %q }) end) ]]):format(path))
t.settle()
t.type "2"
save()
t.ok(t.screen():find("File race.bin is write-protected", 1, true), t.screen())
t.proc.run("chmod", "0644", path)
local file = assert(io.open(path, "wb"))
file:write("wxyz")
file:close()
t.touch(path, 1577966400)
t.proc.run("chmod", "0444", path)
t.keys "y"
t.settle()
t.eq(disk(), "wxyz", "the newer bytes stay")
t.eq(t.lua "return ned.buffer.current().modified", true, "the edit is still unsaved")
