-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Incremental blame prioritizes visible lines and leaves the file editable.
-- ext: git, watch

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.open(dir .. "/src/lib.rs")
t.git.wait(20000)

local function blamed()
  return t.lua [[
    local b = ned.buffer.current()
    return b.read_only and ned.modal.current() == "special"
  ]]
end

local function row(text)
  for line in t.screen():gmatch "[^\n]+" do
    if line:gsub("·", " "):find(text, 1, true) then
      return line
    end
  end
  return ""
end

t.keys "SPC m f"
t.ok(t.screen():find("Blame", 1, true), "the file dispatch shows")
t.keys "b"
local on = false
for _ = 1, 100 do
  t.git.wait(200)
  t.pointer { buffer = "lib.rs", row = 3, col = 1 }
  t.settle()
  if blamed() and row("helper()"):find("Research Bot  ", 1, true) then
    on = true
    break
  end
end
t.ok(on, "blame makes the buffer read-only, in special state")
t.ok(row("helper()"):find("Add helper", 1, true), "the pointer's line names its commit")
t.ok(row("main()"):find("Initial commit", 1, true), "point's line names its commit")
t.eq(select(2, t.screen():gsub("Research Bot", "")), 2, "no heading rows")
t.pointer { kind = "leave", buffer = "lib.rs", row = 3, col = 1 }
t.settle()
t.ok(not row("helper()"):find("Research Bot", 1, true), "gone with the pointer")
t.ok(row("main()"):find("Research Bot", 1, true), "point's stays")

t.keys ","
t.ok(row("helper()"):find("Add helper", 1, true), "`,` moves to the next chunk:\n" .. t.screen())
t.ok(not row("main()"):find("Research Bot", 1, true), "off the line point left")
t.ok(not (t.echo() or ""):find("Add helper", 1, true), "the annotation fits, so it is not echoed")
t.keys "C-w"
t.ok(t.git.wait(20000), "C-w settles")
local short = t.git.git(dir, "rev-parse", "--short", "HEAD").stdout:gsub("%s+$", "")
t.eq(t.echo(), short, "C-w copies the short hash")
t.keys "w"
local full = t.git.git(dir, "rev-parse", "HEAD").stdout:gsub("%s+$", "")
t.eq(t.echo(), full, "w copies the whole hash")
t.keys "."
t.ok(row("main()"):find("Initial commit", 1, true), "`.` moves back:\n" .. t.screen())
t.ok(not row("helper()"):find("Research Bot", 1, true), "off the line point left:\n" .. t.screen())
t.keys ","
t.keys "M-RET"
t.git.wait(20000)
local revision = t.buffer("revision: demo")
t.ok(revision and revision:find("Add helper", 1, true), "M-RET shows the whole commit")
t.eq(t.lua "return ned.buffer.current().name", "revision: demo", "in another window, selected")
t.keys "q"
t.git.wait(20000)
t.eq(t.lua "return ned.buffer.current().name", "lib.rs", "q goes back to the blamed file")

t.keys "SPC m f b"
for _ = 1, 100 do
  t.git.wait(200)
  if not t.lua "return ned.buffer.current().read_only" then
    break
  end
end
t.ok(not t.lua "return ned.buffer.current().read_only", "blame is off again")
t.ok(not t.screen():find("Research Bot", 1, true), "nothing names a commit")

t.keys "SPC m f m"
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if (t.echo() or ""):find("Add helper", 1, true) then
    break
  end
end
t.ok((t.echo() or ""):find("Add helper", 1, true), "blame line names point's commit:\n" .. t.screen())
t.ok(not t.lua "return ned.buffer.current().read_only", "the buffer stays writable")
t.ok(t.lua [[ return ned.modal.current() ~= "special" ]], "in its own state")
t.keys "SPC m f B w"
t.eq(t.lua "return ned.kill.get()", full, "the blame menu copies this line's full hash")
t.keys "SPC m f b"
for _ = 1, 100 do
  t.git.wait(200)
  if blamed() then
    break
  end
end
t.ok(blamed(), "blame in place of blame line")
t.keys "SPC m f b"
t.git.wait(20000)
t.ok(not t.lua "return ned.buffer.current().read_only", "blame is off")

local untracked = dir .. "/untracked.txt"
local file = assert(io.open(untracked, "w"))
file:write("new file\n")
file:close()
t.open(untracked)
t.keys "M-x git.blame_toggle RET"
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if (t.buffer("Messages") or ""):find("git blame", 1, true) then break end
end
t.ok(not t.lua "return ned.buffer.current().read_only", "failed blame releases the untracked file")
t.keys "t"
t.type "editable "
t.keys "ESC"
t.ok(t.buffer("untracked.txt"):find("editable ", 1, true), "the untracked file accepts an edit")

-- A hidden file follows HEAD as soon as the status window gives it back.
local tree = t.git.fixture("linear")
local path = tree .. "/a.txt"
local repo = t.git.open(tree)
local function expect_line(text, subject)
  for _ = 1, 100 do
    t.advance(100)
    t.git.wait(200)
    t.settle()
    if row(text):find(subject, 1, true) then return end
  end
  t.ok(false, "expected " .. subject .. " on " .. text .. "\n" .. t.screen())
end

t.resize(150, 40)
t.file(path, "changed-" .. t.git.git(tree, "show", "HEAD:a.txt").stdout)
t.open(path)
t.keys "M-x git.blame_toggle RET"
expect_line("changed-line 1", "Not Yet Committed")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000))
t.git.fixture_step(tree, "commit", "-qam", "Changed first line")
t.git.refresh(repo)
t.ok(t.git.wait(20000))
t.keys "q"
expect_line("changed-line 1", "Changed first line")

local function switch(branch)
  t.git.fixture_step(tree, "checkout", "-q", branch)
  t.ext("watch", "inject", path, "modified")
  t.ok(t.ext("watch", "wait_idle"))
  t.git.refresh(repo)
end
switch("HEAD~1")
expect_line("line 1", "Initial commit")
switch("main")
expect_line("changed-line 1", "Changed first line")

t.file(path, "  " .. t.git.git(tree, "show", "HEAD:a.txt").stdout)
t.git.fixture_step(tree, "commit", "-qam", "Indent first line")
t.ext("watch", "inject", path, "modified")
t.ok(t.ext("watch", "wait_idle"))
t.git.refresh(repo)
t.ok(t.git.wait(20000))
t.lua [[ ned.view.current():set_selections({0}) ]]
t.keys "B - w w"
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.kill.get()"), t.git.git(tree, "rev-parse", "HEAD").stdout:gsub("%s+$", ""), "copy with whitespace")
t.keys "B"
t.eq(t.lua("return #ned.menu.args()"), 0, "the live blame options survive reopening")
t.keys "C-g"
local function file_copy()
  t.keys "SPC m f B"
  t.eq(t.lua("return #ned.menu.args()"), 0, "File opens Blame with the active switches")
  t.keys "w"
  t.ok(t.git.wait(20000))
  t.eq(t.lua("return ned.kill.get()"), t.git.git(tree, "rev-parse", "HEAD").stdout:gsub("%s+$", ""), "indentation commit")
end
file_copy()
t.keys "q SPC m f B - w m"
t.ok(t.git.wait(20000))
t.ok(not blamed(), "editable line blame")
file_copy()
