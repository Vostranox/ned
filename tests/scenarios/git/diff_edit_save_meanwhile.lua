-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, watch

-- Finishing a diff edit rechecks each file for external changes before saving it.

local t = ned.test
t.scheme "ned-adv360"
local ok, why = t.config [[
  -- The first save waits until the watch has reported another writer's change of the other file.
  ned.on("buffer.pre_save", function(ev)
    if not others then return end
    local other = others[ev.buffer.name]
    others = nil
    ned.fs.write(other.path, "theirs\n")
    for _ = 1, 500 do
      if table.concat(other.minors, " "):find("changed-on-disk", 1, true) then return end
      ned.sleep(10)
    end
  end)
]]
t.ok(ok, why)

local function git(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

local a = t.file("save/a.txt", "one\n")
local dir = a:match("^(.*)/a%.txt$")
local b = t.file("save/b.txt", "one\n")
git(dir, "init", "-q", "-b", "main")
git(dir, "add", ".")
git(dir, "commit", "-q", "-m", "Base")
t.file("save/a.txt", "changed in a\n")
t.file("save/b.txt", "changed in b\n")

local function read(path)
  local file = assert(io.open(path, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

local function settle()
  t.ok(t.git.wait(20000), "the repository and the status settle")
  t.ok(t.ext("watch", "wait_idle"), "the watch settled")
  t.settle()
end

t.open(a)
t.keys "C-x g"
settle()
t.keys "C-x 1"
t.keys "M-4"
settle()
t.keys "C-x C-q"
t.settle()
for _, name in ipairs { "a", "b" } do
  local row = "+changed in " .. name
  local at = ("\n" .. t.buffer("save")):find("\n" .. row, 1, true)
  t.ok(at, t.buffer("save"))
  t.lua(("ned.view.current():set_selections({ %d })"):format(at - 1 + #row))
  t.keys "t"
  t.type ", mine"
  t.keys "ESC"
  t.settle()
end
t.lua [[ others = { ["a.txt"] = ned.buffer.get("b.txt"), ["b.txt"] = ned.buffer.get("a.txt") } ]]
t.keys "C-c C-c"
settle()

local first, second = read(a), read(b)
if first == "theirs\n" then first, second = second, first end
t.ok(first:find("^changed in [ab], mine\n$"), "the first file is saved: " .. first)
t.eq(second, "theirs\n", "the other writer's text stays")
t.ok(t.buffer("Messages"):find(" changed on disk", 1, true), t.buffer("Messages"))
