-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A conflicting diff edit stays in the buffer with a warning and leaves the external change on disk.
-- ext: git, watch

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local path = dir .. "/a.txt"
t.open(path)
t.ok(t.ext("watch", "wait_idle"), "the file is watched")
t.git.wait(20000)
t.keys "M-x"
t.type "git.diff_unstaged"
t.keys "RET"
t.git.wait(20000)

local function disk()
  local file = assert(io.open(path, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

local shown = t.buffer "diff: demo"
local _, at = shown:find("\n+line 3 changed", 1, true)
t.lua(("ned.view.current():set_selections({%d})"):format(at))
t.keys "M-a"
t.settle()
t.keys "t"
t.type " now"
t.keys "ESC"
t.settle()
t.ok(t.buffer("a.txt"):find("\nline 3 changed now\n", 1, true), "the file's buffer took the edit")

local theirs = disk() .. "theirs\n"
local file = assert(io.open(path, "wb"))
file:write(theirs)
file:close()
t.ext("watch", "inject", path, "modified")
t.ok(t.ext("watch", "wait_idle"), "the watch reported the change")
t.settle()
t.expect_messages "a.txt changed on disk"

t.keys "C-x C-s"
t.git.wait(20000)
t.settle()
t.eq(disk(), theirs, "the other program's change stays")
t.ok(t.lua "return ned.buffer.get('a.txt').modified", "the edit waits in the buffer")
t.ok(t.buffer("a.txt"):find("\nline 3 changed now\n", 1, true))
