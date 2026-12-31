-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Each way of creating a repository opens status before the first reads finish.
local t = ned.test
t.scheme "ned-adv360"
t.resize(160, 20)

local function wait_for(text, read)
  read = read or t.screen
  for _ = 1, 200 do
    t.git.wait(50)
    if (read() or ""):find(text, 1, true) then return end
  end
  error(t.screen())
end

local head = "In the beginning there was darkness"
local function create(key, name, expected)
  t.record_screens()
  t.keys(key)
  wait_for(head)
  t.ok(t.git.wait(20000))
  t.eq(t.lua("return ned.buffer.current().name"), name)
  t.keys "g"
  t.ok(t.git.wait(20000))

  local seen, complete = false, false
  for i, frame in ipairs(t.screens()) do
    local rows, mode = frame:match("^(.*\n)([^\n]*)\n[^\n]*\n$")
    if seen or mode:find(" " .. name .. " ", 1, true) then
      seen = true
      rows = rows:gsub("\n+$", "")
      complete = complete or rows == expected
      t.eq(rows, complete and expected or head, ("%s frame %d"):format(name, i))
    end
  end
  t.ok(complete, t.screen())
end

t.open(t.file("outside/README", "file\n"))
t.keys "M-x git.init RET"
wait_for("Create repository in")
t.type "fresh"
t.settle()
create("RET", "fresh", head)

t.open(t.file("dispatch/menu.txt", "file\n"))
t.keys "M-x git.dispatch RET"
wait_for("Init")
t.keys "I"
wait_for("Create repository in")
t.type "another"
t.settle()
create("RET", "another", head)

t.open(t.file("offered/file.txt", "file\n"))
t.keys "M-x git.status RET"
wait_for("Repository")
t.keys "RET"
wait_for("Create repository in")
create("y", "offered", head .. "\n\n▼ Untracked files  1\n⊕ file.txt")

local untracked = t.buffer("offered")
for _, key in ipairs { "U", "S" } do
  t.keys(key)
  t.ok(t.git.wait(20000))
  t.ok(not t.screen():find("Unstage all changes", 1, true), t.screen())
  t.eq(t.buffer("offered"), untracked)
end

local dir = t.file("outside-bare/file", ""):match("^(.*)/file$")
t.eq(t.git.git(dir, "init", "--bare", "remote.git").code, 0)
t.open(dir .. "/remote.git/HEAD")
t.keys "C-x g"
wait_for("Repository")
t.keys "RET"
wait_for("is a bare repository", t.echo)
