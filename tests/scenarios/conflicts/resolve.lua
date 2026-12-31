-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Interrupting the final save leaves the resolution unstaged and the file on disk unchanged.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(100, 60)
local dir = t.git.fixture("demo")
local function git(...)
  return t.git.git(dir, ...)
end
git("stash", "push", "-q", "-u")
git("config", "merge.conflictStyle", "diff3")
git("checkout", "-q", "-b", "topic")
local lines = {}
for n = 1, 24 do
  lines[n] = "line " .. n
end
local changed = { 3, 9, 15, 21 }
for _, n in ipairs(changed) do
  lines[n] = ("line %d on topic"):format(n)
end
t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
git("add", "a.txt")
git("commit", "-q", "-m", "Topic")
git("checkout", "-q", "main")
for _, n in ipairs(changed) do
  lines[n] = ("line %d on main"):format(n)
end
t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
git("commit", "-q", "-a", "-m", "Main")
t.file(dir .. "/.gitattributes", "a.txt conflict-marker-size=12\n")
t.ok(git("merge", "topic").code ~= 0, "the merge stops on the conflicts")

local function wait_for(ready, what)
  for _ = 1, 300 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function count(text, pattern)
  local n = 0
  for _ in text:gmatch(pattern) do
    n = n + 1
  end
  return n
end

local function point_line()
  return tonumber(t.lua [[
    return ned.buffer.current():line_col(ned.window.current():selections()[1].head).line
  ]])
end

local function rules()
  return count(t.screen(), "── ours %(HEAD%) ─")
end

t.open(dir .. "/a.txt")
wait_for(function() return rules() == 4 end, "the rules")
local screen = t.screen()
t.ok(not screen:find("<<<<<<<", 1, true) and not screen:find(">>>>>>>", 1, true), "no marker's text:\n" .. screen)
t.eq(count(screen, "── base %(") + count(screen, "── theirs %(topic%) ─"), 8, "each version named")
t.ok(not screen:find("Ours   Theirs", 1, true), "no chips")

t.keys ","
t.eq(point_line(), 3, "the first conflict's first line")
t.keys "m"
t.settle()
local menu = t.buffer("menu") or ""
t.ok(menu:find("Base", 1, true) and menu:find("The version at point", 1, true), t.screen())
local markers = t.buffer("a.txt")
t.keys "c"
t.expect_echo_match("not available here")
t.eq(t.buffer("a.txt"), markers, "the menu keeps the letter off the marker")
t.keys "C-g"
t.ok(not t.screen():find("m resolve", 1, true), "no key on the first rule")
t.keys ","
t.keys ","
t.keys "."
t.eq(point_line(), 15, "back to the second conflict")
t.expect_echo_match("Conflict 2 of 4")
t.keys "."
t.eq(point_line(), 3, "on the first conflict")

t.lua [[ local b = ned.buffer.current(); ned.window.current():set_selections { b:pos { line = 4 } } ]]
t.keys "t"
t.keys "x"
wait_for(function()
  return t.buffer("a.txt"):find("\nxline 3 on main\n", 1, true) ~= nil and rules() == 4
end, "the edit in ours")
t.keys "ESC"
t.ok(not t.screen():find("m resolve", 1, true), "no key on return to normal state")
t.keys "m"
t.settle()
t.ok(t.screen():find("Resolve the conflict", 1, true), "the menu")
t.keys "t"
wait_for(function() return rules() == 3 end, "the first conflict kept theirs")
t.ok(t.buffer("a.txt"):find("line 2\nline 3 on topic\nline 4\n", 1, true), "their line in place")

t.keys ","
t.keys "m"
t.settle()
t.ok(t.screen():find("Resolve the conflict", 1, true), "the menu")
t.keys "o"
wait_for(function() return rules() == 2 end, "the second kept ours")
t.ok(t.buffer("a.txt"):find("line 8\nline 9 on main\nline 10\n", 1, true), "our line in place")

t.keys ","
t.keys "m"
t.keys "b"
wait_for(function() return rules() == 1 end, "the third kept both")
t.ok(t.buffer("a.txt"):find("line 15 on main\nline 15 on topic\n", 1, true), "both lines")

local function offered()
  return t.screen():find("save and stage it? (y or n)", 1, true) ~= nil
end
local function on_disk()
  local f = assert(io.open(dir .. "/a.txt"))
  local text = f:read("a")
  f:close()
  return text
end
local function unmerged()
  return git("diff", "--name-only", "--diff-filter=U").stdout
end
t.keys ","
t.keys "m"
t.keys "B"
wait_for(offered, "the offer to stage")
t.ok(t.buffer("a.txt"):find("line 20\nline 21\nline 22\n", 1, true), "the base's line in place")

local merged = on_disk()
local ok, err = t.config [[
  ned.on("buffer.pre_save", function()
    if slow_save then ned.sleep(5000) end
  end)
]]
t.ok(ok, err)
t.lua [[ slow_save = true ]]
local function cancelled()
  return count(t.buffer("Messages") or "", "Cancelled")
end
local before = cancelled()
t.keys "y"
-- Settling would move the clock past the hook's sleep.
local function notice()
  return (t.buffer("Messages") or ""):find("Preparing to save .-a%.txt %(C%-g to cancel%)") ~= nil
end
for _ = 1, 200 do
  t.advance(20)
  if notice() then
    break
  end
  t.proc.run("sleep", "0.02")
end
t.ok(notice(), "the save's notice\n" .. t.screen())
t.keys "C-g"
t.advance(6000)
wait_for(function()
  return cancelled() > before or (t.buffer("Messages") or ""):find("Staged a.txt", 1, true)
end, "the end of the save")
t.expect_echo "Cancelled"
t.eq(on_disk(), merged, "nothing written")
t.eq(unmerged(), "a.txt\n", "nothing staged")

t.lua [[ slow_save = false ]]
t.lua [[ ned.spawn(function() ned.command.run("undo.undo") end) ]]
wait_for(function() return rules() == 1 end, "the last conflict back")
t.keys "m"
t.keys "B"
wait_for(offered, "the offer to stage again")
t.keys "y"
wait_for(function() return (t.buffer("Messages") or ""):find("Staged a.txt", 1, true) end, "the stage")
t.eq(unmerged(), "", "no file left unmerged")
t.ok(git("diff", "--cached", "--name-only").stdout:find("a.txt", 1, true) ~= nil, "a.txt staged")
t.eq(on_disk(), t.buffer("a.txt"), "saved before staging")
