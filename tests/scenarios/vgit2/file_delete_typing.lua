-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Deleting a file through Git leaves its buffer open if unsaved edits arrive during the operation.
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")

local function gone(name)
  local f = io.open(g.dir .. "/" .. name, "rb")
  if f then
    f:close()
  end
  return f == nil
end

local function delete(name)
  g.command("git.file_delete")
  g.wait(function() return t.screen():find("Delete " .. name .. "?", 1, true) end, "the question")
end

delete("a.txt")
t.git.lock(g.dir)
t.keys "y"
t.ok(t.git.busy(10000), "git rm waits for the index")
t.lua [[ ned.buffer.get("a.txt"):insert(0, "typed meanwhile\n") ]]
t.git.unlock(g.dir)
g.wait(function() return gone("a.txt") end, "git removes the file")
t.ok(t.git.wait(20000))
t.ok((t.buffer("a.txt") or ""):find("^typed meanwhile\nline 1\n"), "the text typed meanwhile stays:\n" .. t.screen())
t.expect_messages("^Deleted a%.txt; its changed buffer stays open$")

t.open(g.dir .. "/README.md")
t.lua [[ ned.buffer.current():insert(0, "never saved\n") ]]
delete("README.md")
t.keys "y"
g.wait(function() return gone("README.md") end, "git removes the second file")
t.ok(t.git.wait(20000))
t.ok((t.buffer("README.md") or ""):find("^never saved\n"), "edits made before the question stay too")

-- Changing the file's encoding leaves the text and its version alone.
t.open(g.dir .. "/src/lib.rs")
delete("src/lib.rs")
t.git.lock(g.dir)
t.keys "y"
t.ok(t.git.busy(10000), "git rm waits for the index")
t.lua [[ ned.spawn(function() ned.command.run("file.set_encoding", { "utf-16le" }) end) ]]
t.settle()
t.expect_messages("^The buffer is saved in UTF%-16 LE with BOM from now on$")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.git.unlock(g.dir)
g.wait(function() return gone("src/lib.rs") end, "git removes the file with a new encoding")
t.ok(t.git.wait(20000))
t.ok(t.buffer("lib.rs"), "the encoding choice stays with the buffer")
t.expect_messages("^Deleted src/lib%.rs; its changed buffer stays open$")

t.open(g.dir .. "/b.py")
delete("b.py")
t.keys "y"
g.wait(function() return gone("b.py") end, "git removes the third file")
t.ok(t.git.wait(20000))
t.eq(t.buffer("b.py"), nil, "an unchanged buffer goes with its file")
