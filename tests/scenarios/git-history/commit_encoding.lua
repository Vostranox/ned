-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, git
-- A Latin-1 diff leaves the UTF-8 commit message intact with or without verbose output.

local t = ned.test
t.scheme "ned-adv360"
t.ok(t.api.start().edit)
local dir = t.git.fixture("notes")
local path = dir .. "/latin1.txt"

for _, verbose in ipairs { false, true } do
  local file = assert(io.open(path, "wb"))
  file:write(verbose and "caf\233 again\n" or "caf\233\n")
  file:close()
  t.eq(t.git.git(dir, "add", "latin1.txt").code, 0)
  t.open(dir .. "/notes.txt")
  t.keys "M-x git.status_dwim RET"
  t.ok(t.git.wait(20000))
  t.keys "c"
  if verbose then t.keys "- v" end
  t.keys "c"
  t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG")
  t.eq(t.lua "return ned.mode.current()", "git-commit-message")
  t.eq(t.buffer("COMMIT_EDITMSG"):find("diff --git", 1, true) ~= nil, verbose)
  local subject = verbose and "Edit café" or "Write café"
  t.keys "t"
  t.type(subject)
  t.keys "C-c C-c"
  t.ok(t.git.wait(20000))
  t.eq(t.git.git(dir, "log", "-1", "--format=%s").stdout, subject .. "\n")
end
