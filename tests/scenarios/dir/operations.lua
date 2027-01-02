-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Dired file and shell commands act on marked files or the entry at point.

local t = ned.test
t.area_keys()

local first = t.file("ops/alpha.txt", "alpha\n")
local dir = first:match("^(.*)/alpha%.txt$")
t.file("ops/beta.txt", "beta\n")
t.file("ops/sub/inner.txt", "inner\n")
t.symlink("alpha.txt", dir .. "/link")
local long = ("z"):rep(249) .. ".txt"
local copy = ("z"):rep(246) .. "_copy.txt"
local windows = t.lua [[ return ned.os ]] == "windows"
if not windows then
  t.file("ops/" .. long, "original")
  t.file("ops/" .. copy, "earlier")
end

local listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()

local function text()
  return t.buffer(listing)
end

local function goto_name(name)
  local s = text()
  local from = 1
  while true do
    local at = s:find(" " .. name .. "\n", from, true)
    assert(at, "no line of " .. name)
    if s:sub(at - 1, at - 1):match("%d") then
      t.lua(("ned.view.current():set_selections({ %d })"):format(at))
      return
    end
    from = at + 1
  end
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function exists(path)
  return t.proc.run("test", "-e", dir .. "/" .. path).code == 0
end

local function marked()
  local names = {}
  for _, path in ipairs(t.lua "return ned.dir.marked()") do
    names[#names + 1] = path:sub(#dir + 2)
  end
  return table.concat(names, " ")
end

t.keys "+"
t.type "made/deep"
t.keys "RET"
t.settle()
t.ok(exists("made/deep"), "+ made the directory and its parent")
t.ok(text():find(" made\n", 1, true), "the listing shows it")

goto_name "beta.txt"
t.keys "R"
t.type "gamma.txt"
t.keys "RET"
t.settle()
t.ok(exists("gamma.txt") and not exists("beta.txt"), "R renamed beta.txt")

goto_name "gamma.txt"
t.keys "C-,"
t.settle()
t.ok(exists("gamma_copy.txt"), "C-, made gamma_copy.txt")
goto_name "gamma.txt"
t.keys "C-,"
t.settle()
t.ok(exists("gamma_copy2.txt"), "and then gamma_copy2.txt")

if not windows then
  goto_name(long)
  t.keys "C-,"
  t.settle()
  t.eq(t.proc.run("cat", dir .. "/" .. copy).stdout, "earlier")
  t.eq(t.proc.run("cat", dir .. "/" .. ("z"):rep(245) .. "_copy2.txt").stdout, "original")
end

goto_name "gamma_copy.txt"
t.keys "d"
t.ok(text():find("\nD [^\n]* gamma_copy%.txt\n"), "d flags with D")
t.keys "x"
t.ok(t.screen():find("Delete gamma_copy.txt?", 1, true), "x asks")
t.keys "y"
t.settle()
t.ok(not exists("gamma_copy.txt"), "x deleted it")

goto_name "gamma_copy2.txt"
t.keys "D"
t.keys "y"
t.settle()
t.ok(not exists("gamma_copy2.txt"), "D deleted it")

t.keys "% m"
t.type "^g.*txt$"
t.keys "RET"
t.eq(marked(), "gamma.txt", "% m marked the match")
t.keys "U * @"
t.eq(marked(), "link", "* @ marked the link")
t.keys "U"

t.proc.run("touch", "-t", "200101010000", dir .. "/alpha.txt")
t.keys "g"
t.settle()
t.keys "s"
t.expect_echo("Sorted by date")
local by_date = text()
t.ok(by_date:find(" gamma%.txt\n.* alpha%.txt\n"), "alpha.txt, the oldest, comes last: " .. by_date)
t.keys "s"
t.expect_echo("Sorted by name")
t.ok(text():find(" alpha%.txt\n.* gamma%.txt\n"), "by name again")

goto_name "sub"
t.keys "TAB"
t.settle()
t.ok(text():find("\n   │[-.][-rwa][^\n]* inner%.txt\n"), "sub's file inline: " .. text())
goto_name "inner.txt"
t.keys "m"
t.eq(marked(), "sub/inner.txt", "subtree entries take marks")
t.keys "U"
goto_name "inner.txt"
t.keys "<backtab>"
t.settle()
t.ok(not text():find("inner.txt", 1, true), "folded")

t.keys "&"
t.type "true"
t.keys "RET"
t.settle()
t.eq(t.lua [[ return #ned.terminal.list() ]], 1, "& opened a terminal")
t.lua [[ ned.terminal.list()[1]:kill() ]]
t.settle()
t.eq(t.lua [[ return ned.view.current().buffer.name ]], listing, "back in the listing")

goto_name "alpha.txt"
t.keys "m"
goto_name "gamma.txt"
t.keys "m"
t.keys "!"
t.type "cat *"
t.keys "RET"
wait_for(function() return t.buffer("Shell Command Output") == "alpha\nbeta\n" end, "the output")
t.eq(t.buffer("Shell Command Output"), "alpha\nbeta\n", "cat ran once on both files, in listing order")
t.settle()
t.ok(not (t.buffer("Messages") or ""):find("Shell command succeeded", 1, true))
t.ok(not (t.echo() or ""):find("Running cat", 1, true))

t.lua [[ ned.spawn(function() ned.command.run("window.quit") end) ]]
t.settle()
t.eq(t.lua [[ return ned.view.current().buffer.name ]], listing, "back in the listing")
t.keys "U"

goto_name "alpha.txt"
t.keys "!"
t.type(t.windows and "rem" or ":")
t.keys "RET"
wait_for(function() return t.echo() == "(Shell command succeeded with no output)" end, "the empty result")

goto_name "alpha.txt"
t.keys "!"
local ignore = t.windows and " & rem" or "; :"
t.type([[printf 'copy  10%%\rcopy 100%%, done.   \rcopy 100%%, done.\nnext\n']] .. ignore)
t.keys "RET"
wait_for(function()
  local shown = t.buffer("Shell Command Output")
  return shown == "copy 100%, done.\nnext\n"
end, "the progress")
t.eq(t.buffer("Shell Command Output"), "copy 100%, done.\nnext\n", "one line per step")

t.lua [[ ned.spawn(function() ned.command.run("window.quit") end) ]]
t.settle()
goto_name "alpha.txt"
t.keys "!"
t.file("ops/producer.py", [[
import pathlib, time
release = pathlib.Path("release")
print("first batch", flush=True)
while not release.exists():
    time.sleep(0.05)
release.unlink()
print("detail")
raise SystemExit(7)
]])
t.file("ops/producer.py.ps1", [[
Write-Output 'first batch'
while (-not (Test-Path release)) { Start-Sleep -Milliseconds 50 }
Remove-Item release
Write-Output 'detail'
exit 7
]])
local producer = t.command_line(t.stand_in("producer.py"))
t.type(producer)
t.keys "RET"
wait_for(function()
  local result = t.buffer("Shell Command Output") or ""
  return result:find("first batch", 1, true) and result:find("to stop", 1, true)
end, "the first batch while the producer is still running")
t.file("ops/release", "")
wait_for(function()
  local result = t.buffer("Shell Command Output") or ""
  return result:find("detail", 1, true) and result:find("failed with code 7", 1, true)
end, "the command's output and exit status")

t.lua [[ ned.spawn(function() ned.command.run("window.quit") end) ]]
t.settle()
goto_name "alpha.txt"
t.keys "!"
t.type(producer)
t.keys "RET"
wait_for(function()
  local result = t.buffer("Shell Command Output") or ""
  return result:find("to stop", 1, true) and result:find("first batch", 1, true)
end, "the running command")
local stop = assert(t.buffer("Shell Command Output"):match("%(([^()]+) to stop%)"))
t.keys(stop)
local stopped, why = pcall(wait_for, function()
  return (t.buffer("Shell Command Output") or ""):find("Shell command cancelled", 1, true)
end, "the stopped command")
if not stopped then
  t.file("ops/release", "")
  error(why)
end
