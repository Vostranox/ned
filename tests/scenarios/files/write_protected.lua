-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Even an atomic save needs confirmation because renaming can replace a write-protected file.

local t = ned.test
t.scheme "ned-adv360"
local path = t.file("ro.txt", "old  \n")
t.proc.run("chmod", "0444", path)
t.open "ro.txt"

t.eq(t.lua "return ned.buffer.current().read_only", true, "opens read-only")
t.ok(not pcall(function() t.lua [[ned.buffer.current():insert(0, "x")]] end), "refuses an edit")
t.keys "C-x C-q"
t.eq(t.lua "return ned.buffer.current().read_only", false, "C-x C-q makes it editable")

local function disk()
  local f = io.open(path, "rb"); local text = f:read("a"); f:close()
  return text
end

t.lua [[ned.buffer.current():insert(0, "new ")]]
-- A replay holds the gate without a timeout. The question must let the answer through.
t.replay "C-x C-s"
t.settle()
t.ok(t.screen():find("File ro.txt is write-protected; try to save anyway? (y or n)", 1, true),
  "the save asks first")
t.keys "n"
t.settle()
t.expect_messages "Attempt to save to a file that you aren't allowed to write"
t.eq(disk(), "old  \n", "a no leaves the file")
t.expect_text("ro.txt", "new old  \n")
t.eq(t.lua "return ned.buffer.current().modified", true, "and the buffer modified")

t.keys "C-x C-s"
t.settle()
t.keys "y"
t.settle()
t.eq(disk(), "new old\n", "a yes saves")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.eq(t.stat(path).mode, "444", "the file keeps its mode")

t.lua [[ned.buffer.current():insert(0, "newer ")]]
t.keys "M-x"
t.settle()
t.keys "C-x C-s"
t.settle()
t.ok(t.screen():find("File ro.txt is write-protected; try to save anyway? (y or n)", 1, true),
  "the save from a prompt asks first")
t.keys "y"
t.settle()
t.eq(disk(), "newer new old\n", "a yes from a prompt saves")
t.ok(t.buffer("Minibuf-1") ~= nil, "back in the command prompt")

if not t.windows then
  t.keys "C-g"
  t.settle()
  t.keys "M-x file.sudo_edit RET"
  t.settle()
  t.eq(t.lua "return ned.buffer.current().read_only", false, "privileged mode unlocks the buffer")
  t.keys "M-x buffer.revert RET"
  t.settle()
  t.eq(t.lua "return ned.buffer.current().read_only", false, "revert keeps privileged edit access")
  t.lua [[ned.buffer.current():insert(0, "changed ")]]
  t.ok(t.lua "return ned.buffer.current().modified", "editing still works")
end

if not t.windows then
  local dir = t.file("protected/.keep", ""):gsub("/%.keep$", "")
  t.eq(t.proc.run("chmod", "555", dir).code, 0)
  t.replay "C-x C-w"
  t.type(dir .. "/new.txt")
  t.keys "RET"
  t.settle()
  t.eq(t.proc.run("chmod", "755", dir).code, 0)
  t.ok(t.screen():find("File new.txt is not writable; save it as root?", 1, true), t.screen())
  t.keys "n"
  t.settle()
  t.ok(not t.screen():find("save it as root?", 1, true), "the replay took the answer")
  t.ok(not io.open(dir .. "/new.txt", "rb"), "declining leaves the destination absent")
  t.eq(t.lua "return ned.buffer.current().path", path)
  t.eq(t.lua "return ned.buffer.current().modified", true)
end
