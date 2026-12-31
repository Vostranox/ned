-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Restoring a file updates its buffer. Renaming it to the same path leaves it alone.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("staging")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

t.open(dir .. "/a.txt")
t.ok(t.git.wait(20000), "the file opens")
t.lua [[ ned.buffer.current():insert(0, "changed\n") ]]
t.keys "C-x C-s"
t.ok(t.git.wait(20000), "the save settles")
t.ok(git("diff", "--", "a.txt"):find("+changed", 1, true), "a.txt is changed")

t.keys "M-x"
t.type "git.file_dispatch"
t.keys "RET"
t.settle()
t.keys ", R"
t.settle()
t.eq(t.lua "return ned.buffer.current():text()", "Restore a.txt? (y or n) ", "Restore asks")
t.keys "y"
t.ok(t.git.wait(20000), "the restore settles")
t.settle()
t.eq(git("diff", "--", "a.txt"), "", "the file is as git has it")
t.eq(t.buffer("a.txt"), git("show", ":a.txt"), "and so is its buffer")

t.keys "M-x"
t.type "git.file_rename"
t.keys "RET"
t.settle()
t.keys "RET"
t.ok(t.git.wait(20000), "the rename settles")
t.settle()
t.eq(t.echo(), "a.txt keeps its name", "the unchanged name is refused")
t.ok(git("ls-files"):find("a.txt\n", 1, true), "a.txt is still tracked")

t.keys "M-x git.file_rename RET"
t.settle()
t.keys "<home> C-k"
t.type " padded"
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(git("ls-files", "--", " padded"), " padded\n")

t.lua [[ ned.buffer.current():insert(0, "Unsaved\n") ]]
t.keys "M-x git.file_restore RET"
t.settle()
t.keys "y"
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.buffer.current():text()"), "Unsaved\n" .. git("show", ": padded"))
