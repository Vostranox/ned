-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Both comparison layouts keep HEAD read-only and follow edits to the working file.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 24)
local dir = t.git.fixture("demo")
local function git(...)
  local r = t.git.git(dir, ...)
  t.eq(r.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(r.stderr))
end
git("stash", "push", "-q", "-u")
t.file(dir .. "/notes.txt", "one\ntwo\nthree\nfour\nfive\n")
git("add", "notes.txt")
git("commit", "-q", "-m", "Notes")
t.file(dir .. "/notes.txt", "one\n2\n2b\nthree\nfive\nsix\n")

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

local function windows()
  return tonumber(t.lua [[ return #ned.window.list() ]])
end

local function rows(n)
  local text = t.lua(([[ return ned.window.list()[%d]:screen_text() ]]):format(n))
  local out = {}
  for line in (text .. "\n"):gmatch("(.-)\n") do
    out[#out + 1] = line:gsub("\u{b7}", " "):gsub("^%s*%d*%s*", ""):gsub("%s+$", "")
  end
  while #out > 0 and out[#out] == "" do
    out[#out] = nil
  end
  return table.concat(out, "|")
end

local function point_line()
  return tonumber(t.lua [[
    local v = ned.window.current()
    return ned.buffer.current():line_col(v:selections()[1].head).line - 1
  ]])
end

t.open(dir .. "/notes.txt")
t.keys "M-x"
t.type "compare.with_head"
t.keys "RET"
wait_for(function() return windows() == 2 and rows(1):find("four", 1, true) ~= nil end, "HEAD's window")
wait_for(function() return rows(2) == "one|2|2b|three||five|six" end, "the file's rows")
t.eq(rows(1), "one|two||three|four|five", "HEAD's rows face the file's, a filler under `two`")
t.ok(t.buffer("notes.txt @ HEAD"), "HEAD's text is a buffer of its own")

t.keys ","
t.eq(point_line(), 1, "the first hunk")
t.keys ","
t.eq(point_line(), 4, "the deletion of `four` sits before `five`")
t.keys "."
t.eq(point_line(), 1)
t.expect_echo_match("Hunk 1 of 3")

t.keys "t"
t.type ","
t.keys "ESC"
wait_for(function() return rows(2):find("^one|,2|") ~= nil end, "the typed comma")
t.ok(t.buffer("notes.txt"):find(",2\n", 1, true), "the comma is in the file")
t.keys "b"
wait_for(function() return rows(2) == "one|2|2b|three||five|six" end, "the undo")

t.lua [[ ned.window.list()[1]:select() ]]
t.keys "t"
t.type "x"
t.expect_echo("notes.txt @ HEAD is read-only: the file as git holds it")
t.keys "ESC"
t.eq(t.buffer("notes.txt @ HEAD"), "one\ntwo\nthree\nfour\nfive\n", "HEAD's text as git holds it")

t.lua [[ ned.window.list()[2]:select() ]]
t.keys "|"
wait_for(function() return windows() == 1 end, "one window")
wait_for(function() return rows(1) == "one|two|2|2b|three|four|five|six" end, "the woven rows")
t.keys "|"
wait_for(function() return windows() == 2 end, "side by side again")
t.keys "Q"
wait_for(function() return windows() == 1 end, "the end")
t.ok(not t.buffer("notes.txt @ HEAD"), "HEAD's buffer went with the comparison")
t.eq(rows(1), "one|2|2b|three|five|six", "the file as it is")
