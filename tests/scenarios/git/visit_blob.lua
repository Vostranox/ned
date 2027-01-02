-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Visiting a diff line opens the version it came from, including the correct parent for removed lines.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local repo = t.git.open(dir)
t.open(dir .. "/a.txt")
t.git.wait(20000)
local head = t.git.git(dir, "rev-parse", "--short=7", "HEAD").stdout:gsub("%s+$", "")

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function until_(ready, what)
  for _ = 1, 200 do
    if ready() then
      return
    end
    t.git.wait_idle(repo, 100)
    t.settle()
  end
  t.ok(false, "never " .. what)
end

local function go(text)
  local s = "\n" .. t.buffer(current())
  local at = s:find("\n" .. text .. "\n", 1, true)
  t.ok(at, "no line " .. text .. " in\n" .. s)
  t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
end

local function visited()
  return t.lua [[
    local b, v = ned.buffer.current(), ned.view.current()
    local line = b:line_col(v:selections()[1].head).line
    return ("%s|%s|%d|%s"):format(b.name, tostring(b.read_only), line, b:line(line))
  ]]
end

local function visit_status(text)
  t.keys "M-x git.status_dwim RET"
  until_(function() return current() == "demo" end, "the status")
  t.git.wait(20000)
  t.keys "M-4"
  t.git.wait(20000)
  go(text)
  t.keys "RET"
  until_(function() return current() ~= "demo" end, "a visit of " .. text)
  return visited()
end

local INDEX_B = "def f():\n    return 10\n\n\ndef g():\n    return 2\n"

t.eq(visit_status("+    return 10"), "b.py @ index|true|2|    return 10", "a staged line")
t.eq(t.lua "local b = ned.buffer.current(); return b:text(0, b:len())", INDEX_B, "the index's text")
local function reverse_entries(committed)
  for _, keys in ipairs { "SPC m f", "SPC m f B" } do
    t.keys(keys)
    t.ok(t.git.wait(20000))
    local menu = t.buffer("menu")
    for _, label in ipairs { "Who removed", "Last commit with" } do
      t.eq(menu:find(label, 1, true) ~= nil, committed, label)
    end
    t.keys "C-g"
  end
end
reverse_entries(false)
t.keys "M-x git.blame_reverse RET"
until_(function() return (t.echo() or ""):find("Only committed blobs", 1, true) end, "refused index blame")
t.keys "M-x git.blob_previous RET"
until_(function() return current() ~= "b.py @ index" end, "the last committed version")
t.eq(t.lua "return ned.buffer.current():line(2)", "    return 1")
reverse_entries(true)

t.eq(visit_status("-    return 1"), "b.py @ " .. head .. "|true|2|    return 1", "a staged removed line")

t.eq(visit_status("-    return 2"), "b.py @ index|true|6|    return 2", "an unstaged removed line")
t.keys "M-x git.blob_next RET"
until_(function() return current() == "b.py" end, "the work tree after the index")
t.eq(t.lua "return ned.buffer.current():line(6)", "    return 20")

t.eq(visit_status("-line 30"), "a.txt @ " .. head .. "|true|30|line 30", "the old side of a.txt")

t.eq(visit_status("+line 30 changed"), "a.txt|false|30|line 30 changed", "the work tree's file")

t.eq(visit_status("@@ -1,5 +1,5 @@"), "b.py @ index|true|2|    return 10", "a staged hunk's heading")

local function visit_diff(key, text)
  t.keys "M-x git.status_dwim RET"
  until_(function() return current() == "demo" end, "the status")
  t.keys "d"
  t.settle()
  t.keys(key)
  until_(function() return current() == "diff: demo" end, "the diff")
  t.keys "D"
  t.settle()
  t.keys "- w"
  t.ok(t.lua [[ return table.concat(ned.menu.args()):find("--ignore-all-space", 1, true) ~= nil ]])
  t.keys "g"
  -- The previous diff also contains this line. Visit it with -w applied.
  t.ok(t.git.wait(20000), "the refreshed diff settled")
  t.eq(current(), "diff: demo")
  go(text)
  t.keys "RET"
  until_(function() return current() ~= "diff: demo" end, "a visit of " .. text)
  return visited()
end
t.eq(visit_diff("s", "-    return 1"), "b.py @ " .. head .. "|true|2|    return 1", "-w: a staged removed line")
t.eq(visit_diff("u", "-line 30"), "a.txt @ " .. head .. "|true|30|line 30", "-w: a.txt's old side")
t.eq(visit_diff("u", "-    return 2"), "b.py @ index|true|6|    return 2", "-w: b.py's old side")

t.keys "M-x git.status_dwim RET"
until_(function() return current() == "demo" end, "the status")
go(head .. " main Add helper")
t.keys "RET"
until_(function()
  local text = t.buffer("revision: demo")
  return current() == "revision: demo" and text ~= nil and text:find("+fn helper() {}", 1, true) ~= nil
end, "the revision's diff")
go("+fn helper() {}")
t.keys "RET"
until_(function() return current() ~= "revision: demo" end, "a visit of the commit's line")
t.eq(visited(), "src/lib.rs @ " .. head .. "|true|4|fn helper() {}", "a commit's line")
t.eq(
  t.lua "local b = ned.buffer.current(); return b:text(0, b:len())",
  'fn main() {\n    println!("hi");\n}\nfn helper() {}\n',
  "the commit's text"
)

t.git.git(dir, "commit", "-q", "-m", "Return 10")
local commit = t.git.git(dir, "rev-parse", "--short=7", "HEAD").stdout:gsub("%s+$", "")
t.keys "M-x git.status_dwim RET"
until_(function()
  local text = t.buffer("demo")
  return current() == "demo" and text ~= nil and text:find("\n" .. commit .. " main Return 10\n", 1, true) ~= nil
end, "the new commit in the status")
go(commit .. " main Return 10")
t.keys "RET"
until_(function()
  local text = t.buffer("revision: demo")
  return current() == "revision: demo" and text ~= nil and text:find("Parent:     " .. head, 1, true) ~= nil
    and text:find("\n-    return 1\n", 1, true) ~= nil
end, "the new commit's revision")
go("-    return 1")
t.keys "RET"
until_(function() return current() ~= "revision: demo" end, "a visit of the commit's removed line")
t.eq(visited(), "b.py @ " .. head .. "|true|2|    return 1", "a commit's removed line")
