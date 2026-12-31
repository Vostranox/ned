-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
g.git("mv", "README.md", "new.md")
g.git("commit", "-qm", "Rename")
t.open(g.dir .. "/new.md")
local function step(key, name)
  t.keys("SPC m f " .. key)
  g.wait(function() return t.lua "return ned.buffer.current().name" == name end, name)
end

local tip = "new.md @ " .. g.git("rev-parse", "--short", "HEAD")
local old = "README.md @ " .. g.git("log", "-1", "--format=%h", "HEAD^", "--", "README.md")
step("p", tip)
step("p", old)
step("n", tip)
t.eq(t.lua "return ned.buffer.current():text()", g.git("show", "HEAD:new.md") .. "\n")
step("n", "new.md")
local log = "log(main -- new.md): linear"
local function history(follows)
  t.ok(t.git.wait(20000))
  local text = t.buffer(log)
  t.ok(text:find("Rename", 1, true), text)
  t.eq(text:find("Update readme", 1, true) ~= nil, follows, text)
end

step("l", log)
g.point(log, "Update readme")
t.keys "L -f w"
t.git.wait(20000)
t.open(g.dir .. "/new.md")
step("l", log)
history(false)
t.keys "L -f s"
g.point(log, "Update readme")
t.open(g.dir .. "/new.md")
step("l", log)
g.point(log, "Update readme")

local function open_file_log(follows)
  t.open(g.dir .. "/new.md")
  g.command("git.log_buffer_file")
  g.point(log, "Rename")
  history(follows)
end

for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.settle()
  g.command("git.status")
  g.point("linear", "Rename")
  t.keys "L -d C-x C-s C-q"
  open_file_log(true)
  g.command("git.log_refresh_buffer")
  history(true)
  t.keys "L"
  local switches = t.lua [[ return table.concat(ned.menu.args(), " ") ]]
  t.ok(switches:find("--decorate", 1, true) and switches:find("--follow", 1, true), switches)
  t.keys "g"
  history(true)

  -- Saving from the file log can explicitly turn Follow off.
  t.keys "L -f C-x C-s C-q"
  g.command("git.log_refresh_buffer")
  history(false)
  t.keys "L C-x C-k C-q"

  -- The regular Log menu changes the file default without starting a file log.
  g.command("git.status")
  g.point("linear", "Rename")
  t.keys "l -f C-x s C-q"
  open_file_log(false)
  t.keys "l -f C-x s C-q"
  open_file_log(true)
end

g.command("git.status")
g.point("linear", "Rename")
t.keys "r i"
g.point("git-log-select: linear", "Rename")
for _, keys in ipairs { "D", "h D" } do
  t.keys(keys)
  g.wait(function() return (t.buffer("menu") or ""):find("Diff refresh", 1, true) end, keys)
  t.keys "C-q"
  t.settle()
end
t.keys "C-g"
g.wait(function() return t.lua "return ned.buffer.current().name" == "linear" end, "quit dismissed the selector")

-- A remembered name must still lead back to this commit on the new branch.
t.open(g.dir .. "/new.md")
step("p", tip)
step("p", old)
g.git("checkout", "-qb", "other", "HEAD^")
t.file(g.dir .. "/new.md", "unrelated\n")
g.git("add", "new.md")
g.git("commit", "-qm", "Unrelated file")
t.keys "RET"
g.point("README.md", "more")
t.lua(("ned.view.current():set_buffer(ned.buffer.get(%q))"):format(old))
step("n", "README.md")
