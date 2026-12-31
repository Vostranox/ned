-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- A small patch to a large file needs no full blob read.
local t = ned.test
t.lua [[ ned.opt.git.diff_text = "git" ]]
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local block = (("x"):rep(511) .. "\n"):rep(2048)
local function write(prefix)
  local out = assert(io.open(g.dir .. "/large.txt", "wb"))
  assert(out:write(prefix, "traced context\n"))
  for _ = 1, 32 do assert(out:write(block)) end
  out:close()
end
write("")
g.git("add", "large.txt")
g.git("commit", "-qm", "Large base")
write("inserted\n")
g.git("add", "large.txt")
g.command("git.diff_staged")
g.point("diff: linear", " traced context")
g.command("git.log_line")
g.wait(function()
  local current = t.lua "local s = ned.picker.session(); return s and s.current"
  return current and current:find("Large base", 1, true) and t.screen():find("large.txt:2 ", 1, true)
end, "line history maps the context in a blob over 32 MiB")
t.keys "C-g"
