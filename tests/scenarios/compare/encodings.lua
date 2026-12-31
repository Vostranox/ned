-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git

-- HEAD is still UTF-8 after the working file changes to UTF-16 with a mark.

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 24)
local dir = t.git.fixture("demo", "clean")
local function git(...)
  local r = t.git.git(dir, ...)
  t.eq(r.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(r.stderr))
end
t.file(dir .. "/notes.txt", "hello world\n")
git("add", "notes.txt")
git("commit", "-q", "-m", "Notes")
t.file(dir .. "/notes.txt", "\255\254" .. ("hello there\n"):gsub(".", "%0\0"))

t.open(dir .. "/notes.txt")
t.expect_text("notes.txt", "hello there\n")
t.keys "M-x"
t.type "compare.with_head"
t.keys "RET"
for _ = 1, 400 do
  if t.buffer "notes.txt @ HEAD" then break end
  t.git.wait(25)
end
t.eq(t.buffer "notes.txt @ HEAD", "hello world\n")
t.keys "Q"
t.settle()

-- A raw revision can be read but its display escapes must never become file text.
local path = dir .. "/drink.txt"
t.file(path, "caf\233\n")
git("add", "drink.txt")
git("commit", "-q", "-m", "Old encoding")
t.file(path, "café\n")
git("add", "drink.txt")
t.file(path, "tea\n")
t.open(path)
t.keys "M-x"
t.type "compare.with_head"
t.keys "RET"
local function head(text)
  for _ = 1, 400 do
    t.git.wait(25)
    t.settle()
    if t.buffer("drink.txt @ HEAD") == text then return end
  end
  t.eq(t.buffer("drink.txt @ HEAD"), text)
end
head("caf\\351\n")
t.keys "R"
t.expect_echo("Cannot take lines from a raw view")
t.eq(t.buffer("drink.txt"), "tea\n")
t.eq(t.lua "return ned.buffer.get('drink.txt').modified", false)

git("commit", "-q", "-m", "UTF-8")
local frame = t.lua "return ned.frame.current().id"
t.ext("pointer", "focus", frame, false)
t.ext("pointer", "focus", frame, true)
head("café\n")
t.keys "R"
t.settle()
t.eq(t.buffer("drink.txt"), "café\n")
