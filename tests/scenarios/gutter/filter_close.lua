-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc
-- Closing a buffer releases the gutter's filter and Git reader without reporting a read error.

local t = ned.test
local dir = t.git.fixture("demo"):gsub("\\", "/")
-- The fixture's own configuration names programs, which run only in a trusted project.
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(dir))
local attrs = assert(io.open(dir .. "/.gitattributes", "wb"))
attrs:write("a.txt filter=slow\n")
attrs:close()
local config = t.git.git(dir, "config", "filter.slow.smudge", "echo ready >filter-started && exec sleep 60")
t.eq(config.code, 0, config.stderr)
t.open(dir .. "/a.txt")

local function filtering()
  local marker = io.open(dir .. "/filter-started", "rb")
  if not marker then return false end
  marker:close()
  for _, label in ipairs(t.proc.jobs()) do
    if label:find("cat-file --filters", 1, true) then return true end
  end
  return false
end
for _ = 1, 500 do
  if filtering() then break end
  t.git.wait(50)
end
t.ok(filtering(), "the gutter's smudge filter is running in the worktree")
t.lua [[ ned.spawn(function() ned.buffer.get("a.txt"):kill() end) ]]
t.settle()
t.eq(t.lua [[ return ned.buffer.get("a.txt") ~= nil ]], false)
-- Pump the editor so the cancelled read can drop its last cache reference.
for _ = 1, 500 do
  if #t.proc.jobs() == 0 then break end
  t.git.wait(50)
end
t.eq(#t.proc.jobs(), 0, "closing the buffer stopped the filter and batch reader")
t.ok(not (t.buffer("Messages") or ""):find("The git gutter cannot read", 1, true),
  "closing a buffer is not a filter failure")
assert(os.rename(dir, dir .. "-moved"))
assert(os.rename(dir .. "-moved", dir))
