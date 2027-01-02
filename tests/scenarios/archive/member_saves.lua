-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: proc

local t = ned.test
t.scheme "emacs"
local goto_name = dofile(t.root() .. "/tests/scenarios/archive/support/goto_name.lua")

local function member(name, bytes)
  local file = t.file(name, bytes)
  local dir = file:match("^(.*)/")
  if not t.windows then t.eq(t.proc.run("chmod", "600", file).code, 0) end
  local archive = file .. ".tgz"
  t.eq(t.proc.fixture(t.tar(), "-czf", archive, "-C", dir, name).code, 0)
  t.open(archive)
  t.settle()
  -- tar can also store a ._name member for the file's extended attributes.
  goto_name(t.lua("return ned.buffer.current().name"), name)
  t.keys "f"
  t.settle()
  t.eq(t.lua "return ned.buffer.current().read_only", true)
  t.keys "C-x C-q"
  t.settle()
  return dir
end

member("raw.txt", "caf\xe9\n")
t.eq(t.lua "return ned.buffer.current().read_only", true, "a raw display cannot accept edits")
t.expect_messages "Cannot encode a raw view"
t.eq(t.lua [[
  return (pcall(function() ned.buffer.current().read_only = false end))
]], false, "Lua cannot unlock a raw archive member")

local dir = member("private.txt", "text\n")
t.eq(t.lua "return ned.buffer.current().read_only", false, "decoded text can be edited")
t.keys "a C-x C-s copy.txt RET"
t.settle()
t.expect_text("copy.txt", "atext\n")
if not t.windows then t.eq(t.stat(dir .. "/copy.txt").mode, "600") end

if not t.windows then
  member("secret.txt", "secret\n")
  t.keys "M-x hex.mode RET"
  t.settle()
  t.keys "C-x C-w bytes.bin RET"
  t.settle()
  t.eq(t.stat(dir .. "/bytes.bin").mode, "600", "Hex keeps the decoded member private")
end
